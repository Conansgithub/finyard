//! 任务 15 的离屏检查：内置示例插件（`finyard.example`，设计说明 E11），加 F3 第一行、F4「有事的时候彩色对得上」、
//! 摆出来的那一套、测试底座的钟。做法同任务 12 到 14：离屏窗口加真的核心、真的插件进程，都标了 `ignore`，
//! 由 `scripts/wiring.sh` 一项一项跑。看的是界面上画出来的元件（字、位置、柱子的高），不是属性的值。
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value as J, json};
use slint::platform::Key;

use super::card_checks::{host_elems, note_rect};
use super::manager_checks::*;
use super::pixels;
use super::plugui_checks::made;
use super::wire_checks::{RH, RW, Rig, note, ps_tagged, testui, ui_of};
use super::*;
use crate::wire;
use finyard_core::plugins::Action;

const EX: &str = "finyard.example";
const NAME: &str = "示例插件";
const NOTE: &str = "打过招呼了。这一条 4 秒后自己消失。";

// ---------------- 小工具 ----------------

/// 列表第 n 行该有的字，和插件里的算法各写一遍，互相对。
fn want_row(n: u32) -> String {
    format!("第 {n} 行 · {:04x}", n.wrapping_mul(40503) & 0xffff)
}

/// 插件管理开起来、示例插件也在跑。
fn eup(r: &mut Rig) {
    up(r);
    r.until("示例插件在跑", 5000, |r| r.state(EX) == "running");
}

/// 把示例插件放进分区，等它的界面出来（视图好了、画出来了、列表有行）。
fn put(r: &mut Rig, pane: u64) {
    r.pick(pane, EX);
    r.until(&format!("分区 {pane} 里示例插件的界面出来"), 3000, |r| shown(r, pane));
}

/// 这个分区里示例插件的界面画出来了：视图好了、出过一帧、列表造出了行。
fn shown(r: &Rig, pane: u64) -> bool {
    r.view(pane).is_some_and(|v| v.1 == EX) && r.ready_presented(pane) == (true, true) && r.app(|a| a.pane_ui(pane)) == 1 && !ui_of(r).rows(pane).is_empty()
}

/// 问候那一行（元件）：位置、看得见的字、截断了没有。
fn greeting(r: &Rig, pane: u64) -> (Rect, String, bool) {
    let v = ui_of(r).typed(pane, "Greeting", false);
    assert_eq!(v.len(), 1, "分区 {pane} 里问候有 {} 个", v.len());
    let e = &v[0];
    (
        Ui::rect(e),
        e.accessible_label().unwrap_or_default().to_string(),
        e.accessible_description().is_some_and(|d| d == "截断了"),
    )
}

fn greet_text(r: &Rig, pane: u64) -> String {
    greeting(r, pane).1
}

/// 点「打个招呼」。
fn press_greet(r: &mut Rig, pane: u64) {
    let rc = Ui::rect(&ui_of(r).in_inst(pane, "打个招呼"));
    r.resume();
    ui_of(r).click(rc.cx(), rc.cy());
}

/// 点输入框，把里面的字删光。
fn clear_field(r: &mut Rig, pane: u64) {
    let rc = Ui::rect(&ui_of(r).typed(pane, "TextField", false)[0]);
    let u = ui_of(r);
    u.click(rc.cx(), rc.cy());
    // 到行尾：macOS 上是 Cmd+右（见 line_edge）
    line_edge(r, true, false);
    for _ in 0..u.field(pane).chars().count() {
        u.key(Key::Backspace);
    }
    assert_eq!(u.field(pane), "", "输入框没删干净");
}

/// 示例插件弹的、还显示着的通知条：(正文, 通知条的位置)。
fn ex_notes(r: &Rig) -> Vec<(String, Option<Rect>)> {
    let list: Vec<(String, String)> = r.app(|a| {
        a.notes
            .list
            .iter()
            .take(crate::notice::SHOWN)
            .map(|n| (n.from.clone(), n.text.clone()))
            .collect()
    });
    list.into_iter()
        .filter(|(f, _)| f == NAME)
        .map(|(_, t)| {
            let rc = note_rect(r, &t);
            (t, rc)
        })
        .collect()
}

/// 主程序收到过的全部通知（含已经消失的、排着的）：(来源, 等级是 error 吗, 正文)。
fn all_notes(r: &Rig) -> Vec<(String, bool, String)> {
    r.app(|a| {
        a.notes
            .list
            .iter()
            .map(|n| (n.from.clone(), n.level == crate::notice::Level::Error, n.text.clone()))
            .collect()
    })
}

/// host.log 里记的通知条（弹过的全部，含已经消失的）：(来源, 等级, 正文)。
fn logged_notes(r: &Rig) -> Vec<(String, String, String)> {
    r.host_log()
        .lines()
        .filter_map(|l| {
            let rest = &l[l.find("通知条 ")? + "通知条 ".len()..];
            let (_, rest) = rest.split_once('（')?;
            let (head, text) = rest.split_once("）：")?;
            let (from, level) = head.rsplit_once('，')?;
            Some((from.to_string(), level.to_string(), text.to_string()))
        })
        .collect()
}

/// 动静条上看得见的柱子：从旧到新，每格是第几档（看柱子的高：大的那种 4、8、16、24）。
fn strip(r: &Rig, pane: u64) -> Vec<i32> {
    let u = ui_of(r);
    let s = u.typed(pane, "ActivityStrip", false);
    assert_eq!(s.len(), 1, "分区 {pane} 里动静条有 {} 个", s.len());
    let box_ = Ui::rect(&s[0]);
    let mut bars: Vec<Rect> = s[0]
        .query_descendants()
        .find_all()
        .iter()
        .map(Ui::rect)
        .filter(|b| b.w > 0.0 && b.w < 10.0 && (b.y + b.h - box_.y - box_.h).abs() < 0.5)
        .collect();
    bars.sort_by(|a, b| a.x.total_cmp(&b.x));
    bars.dedup_by(|a, b| (a.x - b.x).abs() < 0.5);
    bars.iter()
        .map(|b| match b.h.round() as i32 {
            4 => 0,
            8 => 1,
            16 => 2,
            24 => 3,
            h => panic!("柱子高 {h}，不是四档里的哪一档"),
        })
        .collect()
}

/// 示例插件到现在发过几条消息（心跳不算）：交给界面线程的，加上 `call`。
fn ex_msgs(r: &Rig) -> u64 {
    let calls: u64 = r.app(|a| {
        a.core
            .as_ref()
            .unwrap()
            .plugs
            .call_counts()
            .into_iter()
            .filter(|((id, _), _)| id == EX)
            .map(|(_, n)| n)
            .sum()
    });
    wire::MSGS.with(|m| m.borrow().get(EX).copied().unwrap_or(0)) + calls
}

/// 列表：造出来的行（行号）、看得见的行（整行在列表框里）。
fn list_rows(r: &Rig, pane: u64) -> (Vec<i32>, Vec<(i32, Rect, String)>) {
    let u = ui_of(r);
    let lv = Ui::rect(&u.typed(pane, "ListView", false)[0]);
    let made = u.rows(pane);
    let mut seen = vec![];
    for e in u.typed(pane, "Row", true) {
        let rc = Ui::rect(&e);
        let n: i32 = e.accessible_value().and_then(|s| s.parse().ok()).unwrap_or(-1);
        if rc.y >= lv.y - 0.5 && rc.y + rc.h <= lv.y + lv.h + 0.5 && !seen.iter().any(|s: &(i32, Rect, String)| s.0 == n) {
            let mut labels: Vec<(f32, String)> = e
                .query_descendants()
                .match_type_name("Label")
                .find_all()
                .iter()
                .map(|l| (Ui::rect(l).x, l.accessible_label().unwrap_or_default().to_string()))
                .collect();
            labels.sort_by(|a, b| a.0.total_cmp(&b.0));
            labels.dedup_by(|a, b| a.1 == b.1);
            let text = labels.into_iter().map(|l| l.1).collect::<Vec<_>>().join(" ");
            seen.push((n, rc, text));
        }
    }
    seen.sort_by_key(|s| s.0);
    (made, seen)
}

/// 「列表」那个组名后面的数，看得见的字。
fn list_count(r: &Rig, pane: u64) -> String {
    let u = ui_of(r);
    let g = u.typed(pane, "GroupLabel", false);
    assert_eq!(g.len(), 1, "分区 {pane} 里组名有 {} 个", g.len());
    let labels: Vec<String> = g[0]
        .query_descendants()
        .match_type_name("Label")
        .find_all()
        .iter()
        .filter_map(|l| l.accessible_label().map(|s| s.to_string()))
        .collect();
    labels.join(" ")
}

/// 示例插件的进程（命令行里带着内置目录里它的路径）。
fn ex_procs(r: &Rig) -> Vec<i32> {
    ps_tagged(&r.tag)
        .into_iter()
        .filter(|(_, c)| c.contains("/builtin/example/bin/example"))
        .map(|p| p.0)
        .collect()
}

/// 带插件管理和示例插件：分区 0 插件管理，切出右边一块放示例插件。返回右边那块。
fn with_example(name: &str) -> (Rig, u64) {
    let mut r = mrig(name);
    eup(&mut r);
    let p1 = r.split(0, true);
    put(&mut r, p1);
    (r, p1)
}

// ---------------- 检查 ----------------

/// 第一次打开：空的 FINYARD_HOME，插件管理的列表里「在跑 2」，有示例插件，第二行是「内置」加内存；整窗彩色 0。
#[test]
#[ignore]
fn e_first_open() {
    let mut r = mrig("efirst");
    eup(&mut r);
    r.until("在跑一组有两个", 3000, |r| groups(r, 0).iter().any(|g| g.0 == "在跑" && g.2.len() == 2));
    let g = groups(&r, 0);
    note(&format!("RESULT 组 {g:?}，顶上「{}」", counts(&r, 0)));
    assert_eq!(
        g[0],
        ("在跑".to_string(), "2".to_string(), vec!["插件管理".to_string(), NAME.to_string()]),
        "「在跑」一组不对"
    );
    r.until("示例插件那一行写上内存", 8000, |r| {
        row(r, 0, NAME).is_some_and(|x| x["sub"].as_str().is_some_and(|s| s.starts_with("内置 · ") && s.ends_with(" MB")))
    });
    reveal(&mut r, 0, NAME);
    let x = row(&r, 0, NAME).unwrap();
    assert!(!row_rects(&r, 0, NAME).is_empty(), "示例插件那一行没画出来");
    let c = colored(&mut r);
    note(&format!(
        "RESULT 示例插件那一行第二行「{}」；整窗彩色 {}",
        x["sub"].as_str().unwrap(),
        c.colored
    ));
    assert_eq!(c.colored, 0, "没有事时有彩色：{c:?}");
    r.check_gap();
    r.finish();
}

/// 放进分区：切开，在空分区里点「示例插件」，1 秒内界面出来，列表 1000 行，问候是空的。
#[test]
#[ignore]
fn e_place() {
    let mut r = mrig("eplace");
    eup(&mut r);
    let p1 = r.split(0, true);
    r.spin(200);
    let b = host_elems(&r, p1, NAME);
    assert_eq!(b.len(), 1, "空分区里「示例插件」这个按钮有 {} 个", b.len());
    let t0 = Instant::now();
    click(&mut r, b[0]);
    r.until("界面出来", 1000, |r| shown(r, p1));
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    let (_, vis) = list_rows(&r, p1);
    let count = list_count(&r, p1);
    let (_, text, _) = greeting(&r, p1);
    note(&format!(
        "RESULT 点「示例插件」到界面出来 {ms:.1} ms（限 1000）；组名「{count}」；看得见 {} 行，第一行「{}」；问候「{text}」",
        vis.len(),
        vis[0].2
    ));
    assert_eq!(count, "列表 1000 行");
    assert_eq!(vis[0], (1, vis[0].1, format!("1 {}", want_row(1))));
    assert_eq!(text, "", "问候不是空的");
    r.check_gap();
    r.finish();
}

/// 打招呼：打字点按钮、按回车，问候和通知条对，通知条 3.5 到 4.5 秒消失。
#[test]
#[ignore]
fn e_greet() {
    let (mut r, p) = with_example("egreet");
    for how in ["点按钮", "按回车"] {
        clear_field(&mut r, p);
        ui_of(&r).type_into(p, "finyard");
        let t0 = Instant::now();
        if how == "点按钮" {
            press_greet(&mut r, p);
        } else {
            ui_of(&r).key(Key::Return);
        }
        r.until(&format!("{how}：问候出来"), 2000, |r| greet_text(r, p) == "你好，finyard。");
        r.until(&format!("{how}：通知条出来"), 2000, |r| !ex_notes(r).is_empty());
        let shown_at = t0.elapsed();
        let n = ex_notes(&r);
        assert_eq!(n.len(), 1, "通知条不是 1 条：{n:?}");
        assert_eq!(n[0].0, NOTE);
        let rc = n[0].1.expect("通知条没画出来");
        assert!(rc.x >= 0.0 && rc.y >= 0.0 && rc.x + rc.w <= RW && rc.y + rc.h <= RH, "通知条 {rc:?} 不在窗口里");
        let lvl = all_notes(&r);
        assert!(lvl.iter().all(|x| !x.1), "有 error 通知：{lvl:?}");
        r.until(&format!("{how}：通知条消失"), 6000, |r| ex_notes(r).is_empty());
        let gone = t0.elapsed().as_secs_f64();
        note(&format!(
            "RESULT {how}：问候「你好，finyard。」，通知条「{NOTE}」来源「{NAME}」{:.0} ms 出来，{gone:.3} 秒后消失（限 3.5–4.5）",
            shown_at.as_secs_f64() * 1e3
        ));
        assert!((3.5..=4.5).contains(&gone), "通知条 {gone:.3} 秒后才消失");
    }
    r.check_gap();
    r.finish();
}

/// 名字的边角：空的、前后带空白、500 个字。
#[test]
#[ignore]
fn e_name_edges() {
    let (mut r, p) = with_example("eedges");
    let c = content(&r, p);
    let cases: [(&str, String); 3] = [("空的", String::new()), ("前后带空白", "  前后 有空  ".into()), ("500 个字", "名".repeat(500))];
    for (what, name) in cases {
        clear_field(&mut r, p);
        ui_of(&r).type_into(p, &name);
        press_greet(&mut r, p);
        let want = if name.trim().is_empty() {
            "你好。".to_string()
        } else {
            format!("你好，{}。", name.trim())
        };
        r.until(&format!("{what}：问候"), 3000, |r| greet_text(r, p) == want);
        r.spin(100);
        let (rc, _, cut) = greeting(&r, p);
        let line = r.app(|a| a.theme.number("line-read"));
        assert!((rc.h - line).abs() < 0.5, "{what}：问候高 {}，不是一行", rc.h);
        assert!(
            rc.x >= c.x - 0.5 && rc.y >= c.y - 0.5 && rc.x + rc.w <= c.x + c.w + 0.5 && rc.y + rc.h <= c.y + c.h + 0.5,
            "{what}：问候 {rc:?} 不在内容区 {c:?} 里"
        );
        assert_eq!(cut, what == "500 个字", "{what}：截断了没有不对");
        // 通知条照 E5 不超过 4 行：一行正文高 20，上下留白和来源那一行共 42
        r.until("通知条出来", 2000, |r| ex_notes(r).iter().any(|n| n.1.is_some()));
        let nh = ex_notes(&r).iter().filter_map(|n| n.1).map(|n| n.h).fold(0.0, f32::max);
        assert!(nh <= 4.0 * 20.0 + 42.5, "通知条高 {nh}，超过 4 行");
        note(&format!(
            "RESULT {what}：问候「{}」一行高 {}，截断 {cut}，在内容区里；通知条高 {nh}",
            if want.chars().count() > 20 {
                format!("你好，名…（{} 字）", want.chars().count())
            } else {
                want.clone()
            },
            rc.h
        ));
    }
    r.check_gap();
    r.finish();
}

/// 连着点：10 秒内点 10 下，问候每次都更新，通知条最多 5 条，这一代没被结束，没有 error；再过 10 秒点一下，又能弹。
#[test]
#[ignore]
fn e_burst() {
    let (mut r, p) = with_example("eburst");
    let g = r.generation(EX);
    let t0 = Instant::now();
    let n0 = logged_notes(&r).len();
    for i in 1..=10 {
        clear_field(&mut r, p);
        ui_of(&r).type_into(p, &format!("第{i}下"));
        press_greet(&mut r, p);
        r.until(&format!("第 {i} 下的问候"), 2000, |r| greet_text(r, p) == format!("你好，第{i}下。"));
        r.spin(500);
    }
    let took = t0.elapsed().as_secs_f64();
    let got = logged_notes(&r).len() - n0;
    let errs = logged_notes(&r).iter().filter(|x| x.1 == "Error").count();
    note(&format!(
        "RESULT {took:.1} 秒点 10 下：问候每次都更新；通知条 {got} 条（限 5）；第 {g} 代 → 第 {} 代；error 通知 {errs} 条",
        r.generation(EX)
    ));
    assert!(took < 10.0, "10 下点了 {took:.1} 秒，不在 10 秒内");
    assert_eq!(got, 5, "通知条弹了 {got} 条");
    assert_eq!(r.generation(EX), g, "这一代被结束了");
    assert_eq!(r.state(EX), "running");
    assert_eq!(errs, 0, "有 error 通知");
    // 最早那条到现在过了 10 秒以后再点
    let wait = Duration::from_secs(11).saturating_sub(t0.elapsed());
    r.spin(wait.as_millis() as u64);
    let before = logged_notes(&r).len();
    press_greet(&mut r, p);
    r.until("10 秒以后又能弹", 2000, |r| logged_notes(r).len() > before);
    note("RESULT 过了 10 秒再点一下：又弹了一条");
    r.check_gap();
    r.finish();
}

/// 列表：1000 行；滚到第 500、1000 行看得见、字对；造出来的行不超过看得见的加 4。
#[test]
#[ignore]
fn e_list() {
    let (mut r, p) = with_example("elist");
    assert_eq!(list_count(&r, p), "列表 1000 行");
    for n in [500, 1000] {
        r.resume();
        ui_of(&r).scroll_to(p, n);
        r.spin(100);
        let (made, vis) = list_rows(&r, p);
        let v = vis.iter().find(|v| v.0 == n);
        if v.is_none() {
            // 造出来了但还没整行进框：再滚一格
            let lv = Ui::rect(&ui_of(&r).typed(p, "ListView", false)[0]);
            ui_of(&r).scroll(lv.cx(), lv.cy(), -28.0);
            r.spin(100);
        }
        let (made, vis) = if v.is_none() { list_rows(&r, p) } else { (made, vis) };
        let v = vis.iter().find(|v| v.0 == n).unwrap_or_else(|| panic!("第 {n} 行没整行看得见：{vis:?}"));
        let want = format!("{n} {}", want_row(n as u32));
        note(&format!(
            "RESULT 滚到第 {n} 行：看得见，字「{}」；看得见 {} 行，造出 {} 行",
            v.2,
            vis.len(),
            made.len()
        ));
        assert_eq!(v.2, want, "第 {n} 行的字不对");
        for w in &vis {
            assert_eq!(w.2, format!("{} {}", w.0, want_row(w.0 as u32)), "第 {} 行的字不对", w.0);
        }
        assert!(made.len() <= vis.len() + 4, "造出 {} 行，看得见 {} 行", made.len(), vis.len());
    }
    r.check_gap();
    r.finish();
}

/// 动静条：开着不动 12 秒全最矮、0 条消息；点 1 下一档；3 秒内够 3 下两档；打 10 个字三档；再 6 秒往左挪 2 格；两块一样。
#[test]
#[ignore]
fn e_strip() {
    let (mut r, p) = with_example("estrip");
    // 第二块也放示例插件：上下切开右边那块
    let p2 = r.split(p, false);
    put(&mut r, p2);
    r.spin(500);
    let m0 = ex_msgs(&r);
    r.spin(12_000);
    let m1 = ex_msgs(&r);
    let s0 = strip(&r, p);
    note(&format!("RESULT 不动 12 秒：柱子 {s0:?}，这期间发了 {} 条消息", m1 - m0));
    assert_eq!(s0, vec![0; 20], "不是 20 格全最矮");
    assert_eq!(m1, m0, "没人动它还在发消息");
    // 点 1 下
    press_greet(&mut r, p);
    r.until("最右一格一档", 2000, |r| strip(r, p).iter().sum::<i32>() == 1);
    let s1 = strip(&r, p);
    // 正好跨过一格的边界时，那一下会在倒数第二格：等它挪到左边，下一格刚开始
    r.until("挪了一格（下一格刚开始）", 4000, |r| strip(r, p)[19] == 0 && strip(r, p)[18] == 1);
    let t_cell = Instant::now();
    note(&format!("RESULT 点 1 下：{s1:?}"));
    assert!(s1[19] == 1 || s1[18] == 1, "点 1 下没有一档");
    for _ in 0..3 {
        press_greet(&mut r, p);
    }
    r.until("两档", 1500, |r| strip(r, p)[19] == 2);
    let s2 = strip(&r, p);
    clear_field(&mut r, p);
    ui_of(&r).type_into(p, "abcdefghij");
    r.until("三档", 1500, |r| strip(r, p)[19] == 3);
    let s3 = strip(&r, p);
    let in_cell = t_cell.elapsed();
    note(&format!(
        "RESULT 同一格里点 3 下：{s2:?}；再打 10 个字：{s3:?}（用了 {:.0} ms，一格 3000）",
        in_cell.as_secs_f64() * 1e3
    ));
    assert!(in_cell < Duration::from_millis(2800), "做得太慢，跨了格");
    // 这一格开始以后 6.5 秒：挪了 2 格
    r.spin((Duration::from_millis(6500) - t_cell.elapsed()).as_millis() as u64);
    let s4 = strip(&r, p);
    let s4b = strip(&r, p2);
    note(&format!("RESULT 再等 6 秒：{s4:?}；第二块 {s4b:?}"));
    let mut want = vec![0; 20];
    want[16] = 1;
    want[17] = 3;
    assert_eq!(s4, want, "没往左挪 2 格");
    assert_eq!(s4b, s4, "两块看到的不一样");
    r.check_gap();
    r.finish();
}

/// F3 第一行：两块不串。
#[test]
#[ignore]
fn e_two_views() {
    // 左右两块都放示例插件：两块的列表横着不重叠（造出来的行按横的位置分给分区）
    let mut r = mrig("etwo");
    eup(&mut r);
    let a = 0;
    put(&mut r, a);
    let b = r.split(a, true);
    put(&mut r, b);
    let (va, vb) = (r.view(a).unwrap().0, r.view(b).unwrap().0);
    // 第一块
    ui_of(&r).type_into(a, "甲方");
    press_greet(&mut r, a);
    r.until("第一块的问候", 2000, |r| greet_text(r, a) == "你好，甲方。");
    r.resume();
    ui_of(&r).scroll_to(a, 500);
    // 第二块
    ui_of(&r).type_into(b, "乙方");
    press_greet(&mut r, b);
    r.until("第二块的问候", 2000, |r| greet_text(r, b) == "你好，乙方。");
    r.resume();
    ui_of(&r).scroll_to(b, 200);
    r.spin(300);
    let u = ui_of(&r);
    let (fa, fb) = (u.field(a), u.field(b));
    let (ga, gb) = (greet_text(&r, a), greet_text(&r, b));
    let (ra, rb) = (u.rows(a), u.rows(b));
    note(&format!(
        "RESULT 第一块（视图 {va}）：输入框「{fa}」问候「{ga}」造出 {:?}…；第二块（视图 {vb}）：输入框「{fb}」问候「{gb}」造出 {:?}…",
        ra.first(),
        rb.first()
    ));
    assert_eq!((fa.as_str(), fb.as_str()), ("甲方", "乙方"), "输入框串了");
    assert_eq!(
        (ga.as_str(), gb.as_str()),
        ("你好，甲方。", "你好，乙方。"),
        "问候串了（插件收到的视图编号不对）"
    );
    assert!(ra.contains(&500) && !ra.contains(&200), "第一块造出的行 {ra:?}");
    assert!(rb.contains(&200) && !rb.contains(&500), "第二块造出的行 {rb:?}");
    // 插件设回来的问候各落在发回调的那个视图上
    let applied: Vec<(u64, J)> = r
        .applied
        .borrow()
        .iter()
        .filter(|x| x.1 == EX && x.3 == "greeting")
        .map(|x| (x.2, x.4.clone()))
        .collect();
    assert_eq!(applied, vec![(va, json!("你好，甲方。")), (vb, json!("你好，乙方。"))]);
    // 关掉第一块
    let m0 = made();
    r.app(|a2| a2.close(a));
    r.spin(500);
    clear_field(&mut r, b);
    ui_of(&r).type_into(b, "还在");
    press_greet(&mut r, b);
    r.until("第二块继续能用", 2000, |r| greet_text(r, b) == "你好，还在。");
    note(&format!(
        "RESULT 关掉第一块：界面实例 {m0} → {}，第二块继续能用，列表还在第 200 行附近 {:?}",
        made(),
        ui_of(&r).rows(b).first()
    ));
    assert_eq!(made(), m0, "第二块的界面实例重建了");
    r.check_gap();
    r.finish();
}

/// 没人看就不发：先在视图里点几下让动静条有柱子，关掉视图；之后 30 秒它发了 0 条消息。
#[test]
#[ignore]
fn e_no_view_quiet() {
    let (mut r, p) = with_example("equiet");
    for _ in 0..3 {
        press_greet(&mut r, p);
    }
    r.until("有柱子", 2000, |r| strip(r, p).iter().sum::<i32>() > 0);
    r.app(|a| a.close(p));
    r.spin(500);
    assert!(r.app(|a| a.panes.values().all(|id| id != EX)), "还有视图开着");
    let m0 = ex_msgs(&r);
    r.spin(30_000);
    let m1 = ex_msgs(&r);
    note(&format!(
        "RESULT 没有视图开着的 30 秒：示例插件发了 {} 条消息，还在跑：{}",
        m1 - m0,
        r.state(EX)
    ));
    assert_eq!(m1, m0);
    assert_eq!(r.state(EX), "running");
    r.check_gap();
    r.finish();
}

/// 被杀：kill -9 示例插件，3 秒内回来，样子回到初始；插件管理那一块没动。
#[test]
#[ignore]
fn e_killed() {
    let (mut r, p) = with_example("ekill");
    ui_of(&r).type_into(p, "要丢的");
    press_greet(&mut r, p);
    r.until("有问候、有柱子", 2000, |r| {
        !greet_text(r, p).is_empty() && strip(r, p).iter().sum::<i32>() > 0
    });
    let (g, mpid, m0) = (r.generation(EX), r.pid(MGR), made());
    r.signal(EX, "-9");
    let t = r.until("新一代到位", 3000, |r| r.generation(EX) > g && r.state(EX) == "running" && shown(r, p));
    r.spin(200);
    let (f, gr, s) = (ui_of(&r).field(p), greet_text(&r, p), strip(&r, p));
    let cnt = list_count(&r, p);
    note(&format!(
        "RESULT kill -9 示例插件：{:.0} ms 回来（限 3000）；输入框「{f}」问候「{gr}」柱子和 {}，「{cnt}」；插件管理进程号 {mpid} → {}，界面实例 {m0} → {}",
        t.as_secs_f64() * 1e3,
        s.iter().sum::<i32>(),
        r.pid(MGR),
        made()
    ));
    assert_eq!((f.as_str(), gr.as_str()), ("", ""), "输入框、问候没回到空的");
    assert_eq!(s, vec![0; 20], "动静条不是全 0");
    assert_eq!(cnt, "列表 1000 行");
    assert_eq!(r.pid(MGR), mpid, "插件管理的进程号变了");
    assert_eq!(made(), m0 + 1, "重建的不只示例插件那一个界面实例");
    assert_eq!(ex_procs(&r).len(), 1);
    r.check_gap();
    r.finish();
}

/// 轻插件进程：示例插件开着两块、各 1000 行时 footprint ≤ 5 MB；插件管理照旧 ≤ 5 MB。
#[test]
#[ignore]
fn e_footprint() {
    let (mut r, p) = with_example("efoot");
    let p2 = r.split(p, false);
    put(&mut r, p2);
    r.resume();
    ui_of(&r).scroll_to(p2, 1000);
    r.spin(6000);
    for (id, what) in [(EX, NAME), (MGR, "插件管理")] {
        let fp = finyard_core::procinfo::footprint(r.pid(id)).unwrap_or_else(|| panic!("量不到{what}的 footprint"));
        let mb = fp as f64 / 1048576.0;
        note(&format!("RESULT {what} footprint {fp} 字节 = {mb:.2} MB（限 5 MB）"));
        assert!(mb <= 5.0, "{what} {mb:.2} MB");
    }
    r.finish();
}

/// 宽和窄：1200×800 整块、左右对半、上下对半、四块都排得下；小于清单里的最小尺寸才显示太窄。
#[test]
#[ignore]
fn e_sizes() {
    let mut r = mrig("esizes");
    r.win = (1200.0, 800.0);
    eup(&mut r);
    let check = |r: &mut Rig, panes: &[u64], what: &str| {
        for &p in panes {
            r.app(|a| a.panes.insert(p, EX.into()));
        }
        r.app(|a| a.relayout());
        r.app(|a| a.sync_views());
        r.until(&format!("{what}：每块都显示示例插件"), 5000, |r| panes.iter().all(|p| shown(r, *p)));
        r.spin(200);
        for &p in panes {
            let c = content(r, p);
            let n = layout_ok(r, p, &format!("{what} 分区 {p}"));
            let has_list = !ui_of(r).typed(p, "ListView", false).is_empty();
            note(&format!(
                "RESULT {what}：分区 {p} 内容区 {}×{}，{n} 个元件都在里面，字不叠，列表 {has_list}",
                c.w, c.h
            ));
            assert!(has_list, "{what}：没有列表");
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
    // 再切一刀（290 宽）：小于清单里的最小尺寸，显示太窄
    let p5 = r.split(0, true);
    r.app(|a| a.panes.insert(p5, EX.into()));
    r.app(|a| a.relayout());
    r.until("太窄", 3000, |r| r.app(|a| a.pane_ui(0)) == 3);
    let pr = r.app(|a| a.arrange().0.into_iter().find(|p| p.0 == 0).unwrap().1);
    note(&format!("RESULT 再切成 {}×{}：显示太窄", pr.w, pr.h));
    r.finish();
    // 正好是最小尺寸的一块：照常显示，排得下（列表不到 3 行时不显示列表）
    let man = std::fs::read_to_string(repo().join("plugins/example/plugin.toml")).unwrap();
    let num = |k: &str| -> f32 { man.lines().find_map(|l| l.strip_prefix(&format!("{k} = "))).unwrap().trim().parse().unwrap() };
    let (mw, mh) = (num("min_width"), num("min_height"));
    let mut r = mrig("esizes2");
    // 一块分区比窗口四周各小一条缝（8）
    r.win = (mw + 16.0, mh + 16.0);
    std::fs::write(
        r.home.join("layout.json"),
        format!(
            r#"{{"version":1,"window":{{"w":{},"h":{}}},"tree":{{"pane":0}},"panes":{{"0":{{"plugin":"{EX}"}}}},"focused":0}}"#,
            mw + 16.0,
            mh + 16.0
        ),
    )
    .unwrap();
    r.open();
    r.until("最小尺寸的一块显示示例插件", 8000, |r| {
        r.ready_presented(0) == (true, true) || r.app(|a| a.pane_ui(0)) == 3
    });
    let pr = r.app(|a| a.arrange().0.into_iter().find(|p| p.0 == 0).unwrap().1);
    assert_eq!((pr.w, pr.h), (mw, mh), "这一块不是正好最小尺寸");
    assert_eq!(r.app(|a| a.pane_ui(0)), 1, "正好最小尺寸也显示了太窄");
    let n = layout_ok(&r, 0, "最小尺寸");
    note(&format!("RESULT 正好 {mw}×{mh}：照常显示，{n} 个元件都在内容区里，字不叠"));
    r.check_gap();
    r.finish();
}

/// 插件管理里看它：详情里有文件夹、内存、进程号；关开关，进程没了、分区显示已停；再开，回来。
#[test]
#[ignore]
fn e_in_manager() {
    let (mut r, p) = with_example("emgr");
    select(&mut r, 0, NAME);
    r.until("详情里有内存", 8000, |r| detail(r, 0)["mem"].as_str().is_some_and(|m| m.ends_with(" MB")));
    let d = detail(&r, 0);
    let pid = r.pid(EX);
    note(&format!("RESULT 详情：文件夹「{}」内存「{}」进程「{}」", d["path"], d["mem"], d["proc"]));
    assert!(d["path"].as_str().unwrap().ends_with("/builtin/example"));
    assert!(d["proc"].as_str().unwrap().starts_with(&format!("进程号 {pid} ")));
    // 三行数看得见
    let kv: Vec<String> = visible_parts(&r, 0).into_iter().filter(|x| x.0 == "Label").map(|x| x.2).collect();
    for want in [d["path"].as_str().unwrap(), d["mem"].as_str().unwrap(), d["proc"].as_str().unwrap()] {
        assert!(kv.iter().any(|k| k == want), "详情里看不见「{want}」");
    }
    reveal(&mut r, 0, NAME);
    click_switch(&mut r, 0, NAME);
    r.until("停了", 5000, |r| r.state(EX) == "stopped" && ex_procs(r).is_empty());
    r.until("分区显示已停", 3000, |r| r.app(|a| a.pane_ui(p)) == 6);
    // 已停不是出了问题，没有彩色的卡片（E1）：分区里写「已停」和一句说明，带「启用」
    assert!(!host_elems(&r, p, "已停").is_empty(), "分区里没有「已停」");
    assert!(!host_elems(&r, p, "分区说明").is_empty(), "分区里没有说明");
    assert!(!host_elems(&r, p, "启用").is_empty(), "分区里没有「启用」");
    note("RESULT 关掉开关：进程没了，分区显示「已停」、说明和「启用」");
    reveal(&mut r, 0, NAME);
    click_switch(&mut r, 0, NAME);
    r.until("回来了", 5000, |r| r.state(EX) == "running" && shown(r, p));
    note(&format!("RESULT 再打开：在跑，进程 {:?}，分区里界面回来了", ex_procs(&r)));
    r.check_gap();
    r.finish();
}

/// 摆出来的那一套：`scripts/stage.sh` 摆的文件都在；samples/hello 放进插件目录：2 秒内在「等你」叫「打招呼」，
/// 启用时问一声，答启用以后在跑，和内置的示例插件互不影响。摆的目录由 wiring.sh 给（FINYARD_STAGED）。
#[test]
#[ignore]
fn e_staged() {
    let staged = PathBuf::from(std::env::var_os("FINYARD_STAGED").expect("要先跑 scripts/stage.sh，用 FINYARD_STAGED 给目录"));
    for f in [
        "finyard",
        "finyard-watcher",
        "plugins/manager/bin/manager",
        "plugins/example/bin/example",
        "samples/hello/plugin.toml",
        "samples/hello/ui/main.slint",
        "samples/hello/bin/example",
    ] {
        assert!(staged.join(f).is_file(), "摆出来的没有 {f}");
    }
    let hello = std::fs::read_to_string(staged.join("samples/hello/plugin.toml")).unwrap();
    assert!(hello.contains("id = \"sample.hello\"") && hello.contains("name = \"打招呼\"") && hello.contains("示例插件的一份拷贝，拿来试“放进新插件”"));
    note("RESULT 摆出来的：finyard、finyard-watcher、plugins/manager/bin/manager、plugins/example/bin/example、samples/hello/ 都在，hello 的清单对");
    let mut r = mrig("estaged");
    // 内置插件用摆出来的那一份（拷进带标记的路径，查残留时找得到）
    copy_staged(&staged.join("plugins"), &r.home.join("builtin"));
    eup(&mut r);
    let (epid, eg) = (r.pid(EX), r.generation(EX));
    let p1 = r.split(0, true);
    put(&mut r, p1);
    let stage = r.home.join("stage");
    copy_staged(&staged.join("samples/hello"), &stage.join("hello"));
    r.spin(300);
    let t0 = Instant::now();
    std::fs::rename(stage.join("hello"), user(&r).join("hello")).unwrap();
    wait_group(&mut r, 0, "打招呼", "等你", 2000);
    note(&format!(
        "RESULT mv 进插件目录到「等你」里有「打招呼」{:.0} ms（限 2000）",
        t0.elapsed().as_secs_f64() * 1e3
    ));
    ask_enable(&mut r, 0, "打招呼");
    let c = cf(&r, 0);
    assert!(c.title.contains("打招呼"), "确认框标题「{}」", c.title);
    // 答启用：确认框默认圈着第一个不是危险的按钮「启用」
    ui_of(&r).key(Key::Return);
    r.until("打招呼在跑", 5000, |r| r.state("sample.hello") == "running");
    let p2 = r.split(p1, false);
    r.pick(p2, "sample.hello");
    r.until("打招呼放进分区", 3000, |r| r.ready_presented(p2) == (true, true));
    assert_eq!((r.pid(EX), r.generation(EX)), (epid, eg), "内置的示例插件被动了");
    ui_of(&r).type_into(p2, "拷贝");
    press_greet(&mut r, p2);
    r.until("拷贝打招呼", 2000, |r| greet_text(r, p2) == "你好，拷贝。");
    r.spin(200);
    assert_eq!(greet_text(&r, p1), "", "内置那一块跟着变了");
    note(&format!(
        "RESULT 弹了确认框「{}」，答启用以后在跑；打招呼那块打招呼，内置示例插件那块问候还是空的，进程号 {epid} 没变",
        c.title
    ));
    r.check_gap();
    r.finish();
}

/// 照抄摆出来的目录，可执行文件也抄（`copy_tree` 跳过 bin/）。
fn copy_staged(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let st = std::process::Command::new("/bin/cp").arg("-R").arg(from).arg(to).status().unwrap();
    assert!(st.success(), "拷 {} 失败", from.display());
}

/// 测试底座的钟：同一个测试进程里连着起 6 套带插件管理的，每一套起到列表出来都不超过 1 秒。
#[test]
#[ignore]
fn e_clock() {
    let mut worst = 0.0f64;
    for i in 1..=6 {
        let mut r = mrig(&format!("eclock{i}"));
        let t0 = Instant::now();
        r.open();
        r.until("列表出来", 3000, |r| r.state(MGR) == "running" && row(r, 0, "插件管理").is_some());
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        worst = worst.max(ms);
        note(&format!("RESULT 第 {i} 套：起到列表出来 {ms:.0} ms"));
        r.finish();
    }
    assert!(worst <= 1000.0, "最慢的一套 {worst:.0} ms");
}

// ---------------- 四张彩色图（F4） ----------------

/// 该有彩色的一块：在哪、松绿还是朱红、是什么。
struct Spot {
    rc: Rect,
    alert: bool,
    what: String,
}

/// 从核心报的状态推出来：哪些元件该有彩色。
fn spots(r: &Rig) -> Vec<Spot> {
    let recs: Vec<J> = r.app(|a| a.core.as_ref().unwrap().recs.values().cloned().collect());
    let tone = |st: &str| match st {
        "discovered" => Some(false),
        "error" | "unresponsive" | "manifest_error" | "duplicate" | "gone" => Some(true),
        _ => None,
    };
    let mut out = vec![];
    let u = ui_of(r);
    let panes: Vec<(u64, String)> = r.app(|a| a.panes.iter().map(|(p, id)| (*p, id.clone())).collect());
    for rec in &recs {
        let Some(alert) = tone(rec["state"].as_str().unwrap_or("")) else { continue };
        let id = rec["id"].as_str().unwrap_or("");
        let title = rec["name"].as_str().unwrap_or("");
        for (mp, _) in panes.iter().filter(|p| p.1 == MGR) {
            for rc in row_rects(r, *mp, title) {
                out.push(Spot {
                    rc,
                    alert,
                    what: format!("插件管理（分区 {mp}）「{title}」那一行"),
                });
            }
            let gname = if alert { "出了问题" } else { "等你" };
            let c = content(r, *mp);
            for g in u.of_type("GroupLabel") {
                let rc = Ui::rect(&g);
                let has = g
                    .query_descendants()
                    .match_type_name("Label")
                    .find_all()
                    .iter()
                    .any(|l| l.accessible_label().is_some_and(|t| t == gname));
                if has && inside(&rc, &c) && !out.iter().any(|s| s.rc == rc) {
                    out.push(Spot {
                        rc,
                        alert,
                        what: format!("插件管理（分区 {mp}）组名「{gname}」"),
                    });
                }
            }
            if detail(r, *mp)["name"] == title {
                let card = uniq(u.of_type("Card"))
                    .iter()
                    .map(Ui::rect)
                    .find(|e| inside(e, &c))
                    .unwrap_or_else(|| panic!("选中了「{title}」，详情里没有卡片"));
                out.push(Spot {
                    rc: card,
                    alert,
                    what: format!("插件管理（分区 {mp}）详情里「{title}」的卡片"),
                });
            }
        }
        for (p, _) in panes.iter().filter(|p| p.1 == id) {
            let pr = u.pane_rect(*p);
            for rc in host_elems(r, *p, "分区卡片") {
                out.push(Spot {
                    rc,
                    alert,
                    what: format!("分区 {p}「{title}」的卡片"),
                });
            }
            // 标题栏的状态记号
            let bar = Rect {
                x: pr.x,
                y: pr.y,
                w: pr.w,
                h: 32.0,
            };
            for m in uniq(u.of_type("StatusMark")) {
                let rc = Ui::rect(&m);
                if inside(&rc, &bar) {
                    out.push(Spot {
                        rc,
                        alert,
                        what: format!("分区 {p} 标题栏的状态记号"),
                    });
                }
            }
        }
    }
    out
}

/// 一个场景：彩色像素只落在该有彩色的元件框里；每个该有彩色的地方真的有、颜色对；没有第三种；主程序没弹通知条。
fn judge(r: &mut Rig, scene: &str, want_green: bool, want_red: bool) {
    r.spin(300);
    // 通知条：只许有主程序给「出错」的插件弹的那条（E5），一个出错的插件一条；别的一条都不许有
    let mut want: Vec<(String, bool, String)> = r.app(|a| {
        a.core
            .as_ref()
            .unwrap()
            .recs
            .values()
            .filter(|x| x["state"] == "error")
            .map(|x| {
                (
                    x["name"].as_str().unwrap_or("").to_string(),
                    true,
                    x["reason"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    });
    let mut notes = all_notes(r);
    want.sort();
    notes.sort();
    assert_eq!(notes, want, "[{scene}] 通知条和核心报的状态对不上");
    let mut sp = spots(r);
    for (from, _, text) in &want {
        let rc = note_rect(r, text).unwrap_or_else(|| panic!("[{scene}] 「{from}」出错的通知条没画出来"));
        sp.push(Spot {
            rc,
            alert: true,
            what: format!("主程序为「{from}」弹的通知条"),
        });
    }
    let shot = r.ui().shot();
    let k = r.scale;
    let total = shot.pixels();
    let (mut outside, mut first_out) = (0usize, None);
    let mut hits = vec![(0usize, 0usize); sp.len()];
    for y in 0..shot.h {
        for x in 0..shot.w {
            let [rr, g, b] = shot.px(x, y);
            let (c, h) = pixels::oklch(rr, g, b);
            if c < 0.05 {
                continue;
            }
            let (lx, ly) = (x as f32 / k, y as f32 / k);
            let mut any = false;
            for (i, s) in sp.iter().enumerate() {
                if lx >= s.rc.x - 0.5 && lx < s.rc.x + s.rc.w + 0.5 && ly >= s.rc.y - 0.5 && ly < s.rc.y + s.rc.h + 0.5 {
                    any = true;
                    let right = if s.alert { (15.0..=60.0).contains(&h) } else { (160.0..=205.0).contains(&h) };
                    if right {
                        hits[i].0 += 1;
                    } else {
                        hits[i].1 += 1;
                    }
                }
            }
            if !any {
                outside += 1;
                first_out.get_or_insert((lx, ly, [rr, g, b]));
            }
        }
    }
    note(&format!(
        "RESULT {scene}：彩色 {}（松绿 {}、朱红 {}、第三种 {}）；框外 {outside}；该有彩色的 {} 处：{}",
        total.colored,
        total.green,
        total.red,
        total.third,
        sp.len(),
        sp.iter().zip(&hits).map(|(s, h)| format!("{} {}", s.what, h.0)).collect::<Vec<_>>().join("；")
    ));
    assert_eq!(total.third, 0, "[{scene}] 有第三种颜色");
    assert_eq!((total.green > 0, total.red > 0), (want_green, want_red), "[{scene}] 彩色的种类不对：{total:?}");
    assert_eq!(outside, 0, "[{scene}] 框外有彩色像素，第一个在 {first_out:?}");
    for (s, h) in sp.iter().zip(&hits) {
        assert!(h.0 > 0, "[{scene}] {} 没有{}", s.what, if s.alert { "朱红" } else { "松绿" });
    }
    assert_eq!(sp.is_empty(), !(want_green || want_red), "[{scene}] 该有彩色的元件和场景对不上");
}

/// 四个场景走一遍。`dir` 给了就存图。
fn four_scenes(r: &mut Rig, dir: Option<&Path>) {
    let dump = |r: &mut Rig, name: &str| {
        if let Some(d) = dir {
            r.dump(d, name);
        }
    };
    install_raw(r, &user(r), "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
    // flood 先不启用：没有事
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.flood":{"enabled":false,"dir":"flood"}}}"#).unwrap();
    eup(r);
    let p1 = r.split(0, true);
    put(r, p1);
    let p2 = r.split(p1, false);
    r.spin(300);
    judge(r, "没有事", false, false);
    dump(r, "zc-calm-light");
    // 一个插件到了出错：flood 放进右下那块
    r.act(Action::Enable, "test.flood");
    r.pick(p2, "test.flood");
    r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
    wait_group(r, 0, "发太多", "出了问题", 3000);
    select(r, 0, "发太多");
    judge(r, "一个插件出错", false, true);
    dump(r, "ze-error-light");
    // 两样都有：再放进一个新插件
    let stage = r.home.join("stage");
    install_raw(r, &stage, "new", &ui_toml("test.new", "新来的", "form"), Some("form.slint"));
    std::fs::rename(stage.join("new"), user(r).join("new")).unwrap();
    wait_group(r, 0, "新来的", "等你", 3000);
    judge(r, "两样都有", true, true);
    dump(r, "zf-both-light");
    set_theme(r, "finyard.dark");
    judge(r, "两样都有（深色）", true, true);
    dump(r, "zf-both-dark");
    set_theme(r, "finyard.light");
    // 只有新插件：停用 flood，选中新来的
    r.act(Action::Disable, "test.flood");
    r.until("flood 停了", 5000, |r| r.state("test.flood") == "stopped");
    select(r, 0, "新来的");
    judge(r, "放进一个新插件", true, false);
    dump(r, "zd-waiting-light");
}

/// F4「有事的时候彩色对得上」：四个场景，窗口里都有插件管理和示例插件。
#[test]
#[ignore]
fn e_four_colors() {
    let mut r = mrig("ecolors");
    four_scenes(&mut r, None);
    r.check_gap();
    r.finish();
}

/// 存图（任务 15）：示例插件的样子、四张彩色图、四块。不算检查、不进金样（图里有钟点）。由 `FINYARD_DUMP=<目录> scripts/wiring.sh` 跑。
#[test]
#[ignore]
fn e_dump() {
    let Some(dir) = std::env::var_os("FINYARD_DUMP").map(PathBuf::from) else {
        note("没给 FINYARD_DUMP，不存图");
        return;
    };
    let dir = dir.canonicalize().unwrap();
    // 示例插件整块：打过招呼，动静条上有几格
    {
        let mut r = mrig("edump1");
        r.scale = 2.0;
        eup(&mut r);
        put(&mut r, 0);
        for (i, name) in ["finyard", "示例", "finyard"].iter().enumerate() {
            clear_field(&mut r, 0);
            ui_of(&r).type_into(0, name);
            press_greet(&mut r, 0);
            r.spin(if i < 2 { 3100 } else { 300 });
        }
        r.dump(&dir, "za-greeted-light");
        r.until("通知条都消失", 6000, |r| ex_notes(r).is_empty());
        r.dump(&dir, "z-example-light");
        set_theme(&mut r, "finyard.dark");
        r.dump(&dir, "z-example-dark");
        r.finish();
    }
    // 照样图 ① 摆：左边插件管理，右上示例插件，右下空分区
    {
        let mut r = mrig("edump2");
        r.scale = 2.0;
        // 样图上有一个出错的插件，右下角有它的通知条：用 flood 造一个
        install_raw(&r, &user(&r), "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
        std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.flood":{"enabled":true,"dir":"flood"}}}"#).unwrap();
        eup(&mut r);
        r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
        let p1 = r.split(0, true);
        put(&mut r, p1);
        r.split(p1, false);
        // 左边宽一些，像样图
        r.app(|a| {
            if let crate::layout::Node::Split { ratio, .. } = &mut a.tree {
                *ratio = 0.64;
            }
            a.relayout();
        });
        ui_of(&r).type_into(p1, "finyard");
        press_greet(&mut r, p1);
        r.until("问候", 2000, |r| greet_text(r, p1) == "你好，finyard。");
        select(&mut r, 0, NAME);
        r.spin(400);
        r.dump(&dir, "zb-like-ref-light");
        set_theme(&mut r, "finyard.dark");
        r.dump(&dir, "zb-like-ref-dark");
        r.finish();
    }
    // 四张彩色图
    {
        let mut r = mrig("edump3");
        r.scale = 2.0;
        four_scenes(&mut r, Some(&dir));
        r.finish();
    }
    // 选中插件管理自己（任务 15 追加）
    {
        let mut r = mrig("edump5");
        r.scale = 2.0;
        eup(&mut r);
        select(&mut r, 0, "插件管理");
        r.until("日志", 8000, |r| r.get(0, "log").as_array().is_some_and(|a| !a.is_empty()));
        r.dump(&dir, "zh-manager-self-light");
        r.finish();
    }
    // 一个插件出错、右下角有主程序的通知条（任务 15 追加）
    {
        let mut r = mrig("edump6");
        r.scale = 2.0;
        install_raw(&r, &user(&r), "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
        std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.flood":{"enabled":true,"dir":"flood"}}}"#).unwrap();
        eup(&mut r);
        let p1 = r.split(0, true);
        r.pick(p1, "test.flood");
        r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error" && !all_notes(r).is_empty());
        r.dump(&dir, "zi-error-notice-light");
        r.finish();
    }
    // 四块，两块是示例插件
    {
        let mut r = mrig("edump4");
        r.scale = 2.0;
        eup(&mut r);
        let p1 = r.split(0, true);
        let p2 = r.split(0, false);
        let p3 = r.split(p1, false);
        put(&mut r, p1);
        put(&mut r, p3);
        let _ = p2;
        ui_of(&r).type_into(p1, "左上");
        press_greet(&mut r, p1);
        r.resume();
        ui_of(&r).scroll_to(p3, 500);
        r.until("通知条消失", 6000, |r| ex_notes(r).is_empty());
        r.dump(&dir, "zg-four-light");
        r.finish();
    }
    note("RESULT 存图 12 张");
}

// ---------------- 任务 15 追加：固定的插件、出错时主程序弹通知条 ----------------

/// 主程序弹的、还在的通知条（含排着的）：(来源, 是 error 吗, 正文)。
fn host_notes(r: &Rig) -> Vec<(String, bool, String)> {
    all_notes(r)
}

/// 点主程序画的按钮（按字找，落在这个分区的内容区里）。
fn click_host(r: &mut Rig, pane: u64, text: &str) {
    let b = host_elems(r, pane, text);
    assert!(!b.is_empty(), "分区 {pane} 里没有「{text}」");
    click(r, b[0]);
}

/// 固定的那一行：插件管理那一行没有开关（那个位置什么都没画），第二行是「内置 · 一直开着」加内存；示例插件那一行有开关；
/// 1200×800 左右对半切时这一行第二行完整。
#[test]
#[ignore]
fn e_fixed_row() {
    let mut r = mrig("efixrow");
    r.win = (1200.0, 800.0);
    eup(&mut r);
    r.until("插件管理那一行写上内存", 8000, |r| {
        row(r, 0, "插件管理").is_some_and(|x| x["sub"].as_str().is_some_and(|s| s.starts_with("内置 · 一直开着 · ") && s.ends_with(" MB")))
    });
    let check = |r: &Rig, what: &str| {
        let rr = row_rect(r, 0, "插件管理");
        // 开关原来在这一行最右边 unit*10 宽：那一块里没有元件
        let right = Rect {
            x: rr.x + rr.w - 48.0,
            y: rr.y,
            w: 48.0,
            h: rr.h,
        };
        let u = ui_of(r);
        for ty in ["Switch", "SwitchLook", "Button"] {
            let n = uniq(u.of_type(ty)).iter().map(Ui::rect).filter(|e| inside(e, &right)).count();
            assert_eq!(n, 0, "[{what}] 插件管理那一行右边有 {ty}");
        }
        assert!(in_row(r, 0, NAME, "Switch").is_some(), "[{what}] 示例插件那一行没有开关");
        let ls = row_labels(r, 0, "插件管理");
        let sub = ls
            .iter()
            .find(|l| l.1.starts_with("内置"))
            .unwrap_or_else(|| panic!("[{what}] 第二行没画出来：{ls:?}"));
        assert!(!sub.2, "[{what}] 第二行「{}」截断了", sub.1);
        note(&format!(
            "RESULT {what}：插件管理那一行右边没有开关、按钮；第二行「{}」完整；示例插件那一行有开关",
            sub.1
        ));
    };
    check(&r, "整块");
    let p1 = r.split(0, true);
    r.spin(500);
    check(&r, "左右对半");
    let _ = p1;
    r.check_gap();
    r.finish();
}

/// 详情里没有重启：选中插件管理，详情里没有按钮；选中示例插件，有「重启」。
#[test]
#[ignore]
fn e_fixed_detail() {
    let mut r = mrig("efixdet");
    eup(&mut r);
    select(&mut r, 0, "插件管理");
    r.spin(300);
    let c = content(&r, 0);
    let list_right = c.x + 4.0 + 372.0f32.min((c.w - 16.0) / 2.0);
    let btns: Vec<Rect> = uniq(ui_of(&r).of_type("Button"))
        .iter()
        .map(Ui::rect)
        .filter(|e| inside(e, &c) && e.x > list_right)
        .collect();
    let d = detail(&r, 0);
    note(&format!(
        "RESULT 选中插件管理：详情里按钮 {} 个；b1「{}」b2「{}」",
        btns.len(),
        d["b1"],
        d["b2"]
    ));
    assert!(btns.is_empty(), "详情里有按钮：{btns:?}");
    select(&mut r, 0, NAME);
    r.spin(300);
    assert!(detail_button(&r, 0, "重启").is_some(), "示例插件的详情里没有重启");
    note("RESULT 选中示例插件：有「重启」");
    r.check_gap();
    r.finish();
}

/// 停不了、在跑时不能重启：经主程序的入口停用、重启插件管理：在跑，进程号、代次没变，settings.json 里没有它的记录。
/// 别的插件经 host.plugins 来停它：在 discovery.sh 的 fixed_plugin 里（内置、带 host.plugins 的测试插件只能在那套里造）。
#[test]
#[ignore]
fn e_fixed_no_stop() {
    let mut r = mrig("efixstop");
    eup(&mut r);
    let (pid, g) = (r.pid(MGR), r.generation(MGR));
    r.act(Action::Disable, MGR);
    r.spin(1500);
    r.act(Action::Restart, MGR);
    r.spin(1500);
    let set = std::fs::read_to_string(r.home.join("settings.json")).unwrap_or_default();
    note(&format!(
        "RESULT 主程序入口停用、重启插件管理：状态 {}，进程号 {pid} → {}，代次 {g} → {}；settings.json「{set}」",
        r.state(MGR),
        r.pid(MGR),
        r.generation(MGR)
    ));
    assert_eq!((r.state(MGR).as_str(), r.pid(MGR), r.generation(MGR)), ("running", pid, g));
    assert!(!set.contains(MGR), "settings.json 里多了它的记录");
    assert!(r.host_log().contains("固定的插件"), "host.log 里没有拒绝的记录");
    r.check_gap();
    r.finish();
}

/// 设置文件不认：settings.json 里把插件管理写成停用再开：它在跑，列表出来，host.log 里有那一行，文件没被改。
#[test]
#[ignore]
fn e_fixed_settings() {
    let mut r = mrig("efixset");
    let text = r#"{"plugins":{"finyard.manager":{"enabled":false,"dir":"manager"}}}"#;
    std::fs::write(r.home.join("settings.json"), text).unwrap();
    eup(&mut r);
    r.spin(1000);
    let now = std::fs::read_to_string(r.home.join("settings.json")).unwrap();
    let line = r.host_log().lines().find(|l| l.contains("固定的插件，不认")).map(String::from);
    note(&format!(
        "RESULT 写成停用再开：插件管理 {}，列表 {} 行；host.log「{line:?}」；settings.json 没改：{}",
        r.state(MGR),
        rows(&r, 0).len(),
        now == text
    ));
    assert_eq!(r.state(MGR), "running");
    assert!(line.is_some());
    assert_eq!(now, text, "settings.json 被改了");
    r.check_gap();
    r.finish();
}

/// 修得了：没响应时点卡片上的「重启」，起新一代、列表回来；60 秒内杀 3 次到出错，点「重启」，起新一代、列表回来。
#[test]
#[ignore]
fn e_fixed_repair() {
    let mut r = mrig("efixfix");
    eup(&mut r);
    // 没响应
    let g = r.generation(MGR);
    r.signal(MGR, "-STOP");
    r.until("盖上没响应的卡片", 6000, |r| r.app(|a| a.pane_ui(0)) == 5);
    assert!(!host_elems(&r, 0, "没响应卡片").is_empty());
    click_host(&mut r, 0, "重启");
    r.until("新一代、列表回来", 5000, |r| {
        r.generation(MGR) > g && r.state(MGR) == "running" && row(r, 0, "插件管理").is_some()
    });
    note(&format!("RESULT 没响应：点卡片上的重启，第 {g} 代 → 第 {} 代，列表回来", r.generation(MGR)));
    // 出错：杀 3 次
    for i in 1..=3 {
        let g = r.generation(MGR);
        r.signal(MGR, "-9");
        if i < 3 {
            r.until("回来", 3000, |r| r.generation(MGR) > g && r.state(MGR) == "running");
        }
    }
    r.until("出错的卡片", 3000, |r| r.state(MGR) == "error" && !host_elems(r, 0, "分区卡片").is_empty());
    let g = r.generation(MGR);
    click_host(&mut r, 0, "重启");
    r.until("新一代、列表回来", 5000, |r| {
        r.generation(MGR) > g && r.state(MGR) == "running" && row(r, 0, "插件管理").is_some()
    });
    note(&format!(
        "RESULT 杀 3 次到出错：分区是出错的卡片；点重启，第 {} 代在跑，列表回来",
        r.generation(MGR)
    ));
    r.check_gap();
    r.finish();
}

/// 出错时弹：flood 到出错，有 1 条 error 通知条，来源是它的名字，正文和 list 的 reason 一样。
#[test]
#[ignore]
fn e_err_notice() {
    let mut r = mrig("eerrn");
    install_raw(&r, &user(&r), "flood", &ui_toml("test.flood", "发太多", "flood"), Some("form.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.flood":{"enabled":true,"dir":"flood"}}}"#).unwrap();
    eup(&mut r);
    r.until("flood 出错", 25_000, |r| r.state("test.flood") == "error");
    r.spin(500);
    let n = host_notes(&r);
    let reason = r.rec("test.flood")["reason"].as_str().unwrap().to_string();
    note(&format!("RESULT flood 出错：通知条 {n:?}；list 的原因「{reason}」"));
    assert_eq!(n, vec![("发太多".to_string(), true, reason.clone())]);
    assert!(note_rect(&r, &reason).is_some(), "通知条没画出来");
    r.check_gap();
    r.finish();
}

/// 别的错照旧弹：确认框开着时把文件夹删掉再答启用（回 not_found）：插件管理弹了它自己那条，主程序没弹。
#[test]
#[ignore]
fn e_err_other_errors() {
    let mut r = mrig("eerro");
    install_raw(&r, &user(&r), "a", &ui_toml("test.a", "甲", "form"), Some("form.slint"));
    eup(&mut r);
    wait_group(&mut r, 0, "甲", "等你", 3000);
    ask_enable(&mut r, 0, "甲");
    std::fs::remove_dir_all(user(&r).join("a")).unwrap();
    r.until("甲从列表里没了", 5000, |r| row(r, 0, "甲").is_none());
    ui_of(&r).key(Key::Return);
    r.until("插件管理弹了", 5000, |r| host_notes(r).iter().any(|(f, _, _)| f == "插件管理"));
    r.spin(500);
    let n = host_notes(&r);
    note(&format!("RESULT 回 not_found 的启用：通知条 {n:?}"));
    assert_eq!(n.len(), 1);
    assert!(n[0].1 && n[0].2.contains("甲") && n[0].2.contains("启用"));
    r.check_gap();
    r.finish();
}

/// 换字不另加、好了就收掉、点掉：界面文件坏的插件出错 → 换一个坏法再点重启又出错（还是 1 条，字换了）→ 修好再点重启到在跑（没了）；
/// 再弄坏到出错 → 停用（没了）；再启用到出错 → 点通知条的关闭（没了，还是出错，不弹回来）。
#[test]
#[ignore]
fn e_err_lifecycle() {
    let mut r = mrig("eerrl");
    let u = user(&r);
    install_raw(&r, &u, "bad", &ui_toml("test.bad", "界面坏的", "form"), Some("badui.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.bad":{"enabled":true,"dir":"bad"}}}"#).unwrap();
    eup(&mut r);
    r.until("出错", 8000, |r| r.state("test.bad") == "error");
    r.spin(300);
    let reason = |r: &Rig| r.rec("test.bad")["reason"].as_str().unwrap_or("").to_string();
    let r1 = reason(&r);
    assert_eq!(host_notes(&r), vec![("界面坏的".to_string(), true, r1.clone())]);
    // 换一个坏法，点重启
    let ui = u.join("bad/ui/main.slint");
    std::fs::write(
        &ui,
        "import { Nope } from \"@finyard\";\nexport global Bridge {}\nexport component Main inherits FocusScope {}\n",
    )
    .unwrap();
    select(&mut r, 0, "界面坏的");
    let b = detail_button(&r, 0, "重启").expect("出错的详情里没有重启");
    click(&mut r, b);
    r.until("又出错、原因换了", 8000, |r| r.state("test.bad") == "error" && reason(r) != r1);
    r.spin(500);
    let r2 = reason(&r);
    let n = host_notes(&r);
    note(&format!("RESULT 点重启又出错：通知条 {n:?}（原来的原因「{r1}」）"));
    assert_eq!(n, vec![("界面坏的".to_string(), true, r2.clone())], "不是换字");
    assert!(note_rect(&r, &r2).is_some(), "画出来的不是新的字");
    // 修好再点重启
    std::fs::copy(testui("form.slint"), &ui).unwrap();
    let b = detail_button(&r, 0, "重启").unwrap();
    click(&mut r, b);
    r.until("在跑", 8000, |r| r.state("test.bad") == "running");
    r.spin(300);
    assert!(host_notes(&r).is_empty(), "到在跑了通知条还在：{:?}", host_notes(&r));
    note("RESULT 修好点重启到在跑：通知条没了");
    // 再弄坏（在跑时重启照用编好的界面文件，所以先停用、再启用，启用会重编），到出错，然后停用
    std::fs::copy(testui("badui.slint"), &ui).unwrap();
    r.act(Action::Disable, "test.bad");
    r.until("停了", 5000, |r| r.state("test.bad") == "stopped");
    r.act(Action::Enable, "test.bad");
    r.until("出错", 8000, |r| r.state("test.bad") == "error");
    r.until("弹了", 2000, |r| host_notes(r).len() == 1);
    r.act(Action::Disable, "test.bad");
    r.until("停了", 5000, |r| r.state("test.bad") == "stopped");
    r.spin(300);
    assert!(host_notes(&r).is_empty(), "停用了通知条还在");
    note("RESULT 出错以后停用：通知条没了");
    // 再启用到出错，点掉
    r.act(Action::Enable, "test.bad");
    r.until("出错", 8000, |r| r.state("test.bad") == "error");
    r.until("弹了", 2000, |r| host_notes(r).len() == 1);
    let t = host_notes(&r)[0].2.clone();
    r.spin(200);
    super::card_checks::close_note(&mut r, &t);
    r.spin(3000);
    note(&format!("RESULT 点关闭：通知条 {:?}，状态 {}", host_notes(&r), r.state("test.bad")));
    assert!(host_notes(&r).is_empty(), "点掉以后又弹回来了");
    assert_eq!(r.state("test.bad"), "error");
    r.check_gap();
    r.finish();
}

/// 别的状态不弹：没响应、清单有错、重名、不在了各造一个，通知条 0 条。
#[test]
#[ignore]
fn e_err_other_states() {
    let mut r = mrig("eerrs");
    let u = user(&r);
    install_raw(&r, &u, "kit", &ui_toml("test.kit", "小插件", "form"), Some("form.slint"));
    install_raw(&r, &u, "gone", &ui_toml("test.gone", "要删的", "form"), Some("form.slint"));
    install_raw(&r, &u, "dupa", &ui_toml("test.dup", "重名一", "form"), Some("form.slint"));
    install_raw(&r, &u, "dupb", &ui_toml("test.dup", "重名二", "form"), Some("form.slint"));
    std::fs::create_dir_all(u.join("broken")).unwrap();
    std::fs::write(u.join("broken/plugin.toml"), "id = \"test.broken\"\n").unwrap();
    std::fs::write(
        r.home.join("settings.json"),
        r#"{"plugins":{"test.kit":{"enabled":true,"dir":"kit"},"test.gone":{"enabled":true,"dir":"gone"}}}"#,
    )
    .unwrap();
    eup(&mut r);
    r.until("两个在跑", 5000, |r| r.state("test.kit") == "running" && r.state("test.gone") == "running");
    r.signal("test.kit", "-STOP");
    std::fs::remove_dir_all(u.join("gone")).unwrap();
    r.until("四种都到了", 8000, |r| {
        r.state("test.kit") == "unresponsive"
            && r.state("test.gone") == "gone"
            && r.state("test.dup") == "duplicate"
            && r.app(|a| a.core.as_ref().unwrap().recs.values().any(|x| x["state"] == "manifest_error"))
    });
    r.spin(1000);
    let n = host_notes(&r);
    note(&format!("RESULT 没响应、不在了、重名、清单有错：通知条 {n:?}"));
    assert!(n.is_empty());
    r.signal("test.kit", "-CONT");
    r.check_gap();
    r.finish();
}

// ---------------- 任务 15 补一轮：输入框跟着光标滚；动作没成时一定有人出声 ----------------

/// 输入框看得见的几样：框（TextField）、露出字的那一段（框里左右各留 13）、字的那个元件（TextInput，有字那么宽）。
fn field_parts(r: &Rig, pane: u64) -> (Rect, Rect, Rect) {
    let u = ui_of(r);
    let f = Ui::rect(&u.typed(pane, "TextField", false)[0]);
    let clip = Rect {
        x: f.x + 13.0,
        y: f.y,
        w: f.w - 26.0,
        h: 32.0,
    };
    let inputs: Vec<Rect> = u
        .of_type("TextInput")
        .iter()
        .map(Ui::rect)
        .filter(|t| t.cy() >= f.y && t.cy() < f.y + f.h && t.x < f.x + f.w && t.x + t.w > f.x)
        .collect();
    assert!(!inputs.is_empty(), "分区 {pane} 里找不到 TextInput");
    (f, clip, inputs[0])
}

/// 光标画在哪（逻辑像素的横坐标）：在框的整个宽里找一列，从上到下有 14 个逻辑像素以上是墨色的。
/// 字母 a 只有 7 个像素高，框的边不在找的范围里（左右各让开 2）。找不到就是光标没画在框里。
fn cursor_x(r: &Rig, f: &Rect) -> Option<f32> {
    let s = r.ui().shot();
    let k = r.scale;
    let (x0, x1) = (((f.x + 2.0) * k) as usize, ((f.x + f.w - 2.0) * k) as usize);
    let (y0, y1) = (((f.y + 2.0) * k) as usize, ((f.y + 30.0) * k) as usize);
    (x0..x1)
        .rev()
        .find(|&x| (y0..y1).filter(|&y| s.px(x, y).iter().all(|c| *c < 0x50)).count() as f32 >= 14.0 * k)
        .map(|x| x as f32 / k)
}

/// 框里这一段有没有画着字（有墨色的像素）。
fn ink_between(r: &Rig, f: &Rect, xa: f32, xb: f32) -> bool {
    let s = r.ui().shot();
    let k = r.scale;
    let (y0, y1) = (((f.y + 2.0) * k) as usize, ((f.y + 30.0) * k) as usize);
    (((xa * k) as usize)..((xb * k) as usize)).any(|x| (y0..y1).any(|y| s.px(x, y).iter().all(|c| *c < 0x80)))
}

/// 输入框那一块的像素（比框四周各大 2，带上正在输入的那一圈）。
fn field_pixels(r: &Rig, f: &Rect) -> Vec<u8> {
    let s = r.ui().shot();
    let k = r.scale;
    let mut out = vec![];
    for y in (((f.y - 2.0) * k) as usize)..(((f.y + 34.0) * k) as usize) {
        for x in (((f.x - 2.0) * k) as usize)..(((f.x + f.w + 2.0) * k) as usize) {
            out.extend_from_slice(&s.px(x, y));
        }
    }
    out
}

/// 到行首、行尾。这台机器是 macOS：Slint 在苹果系统上不认 Home、End 两个键（照系统的习惯），
/// 到行首行尾是 Cmd+左、Cmd+右；Slint 里 Cmd 记成 Control。`shift` 为真时带着选中。
fn line_edge(r: &Rig, end: bool, shift: bool) {
    let u = ui_of(r);
    let mods: &[Key] = if shift { &[Key::Shift, Key::Control] } else { &[Key::Control] };
    for m in mods {
        u.window.dispatch_event(WindowEvent::KeyPressed { text: (*m).into() });
    }
    u.key(if end { Key::RightArrow } else { Key::LeftArrow });
    for m in mods {
        u.window.dispatch_event(WindowEvent::KeyReleased { text: (*m).into() });
    }
    u.pump();
}

/// 光标在结尾时该有的样子：光标画在框里、离框的右边线不超过一个留白（13）；最后一个字紧挨在光标左边、看得见。
fn at_end(r: &Rig, pane: u64, what: &str) -> f32 {
    let (f, clip, t) = field_parts(r, pane);
    let cx = cursor_x(r, &f).unwrap_or_else(|| panic!("[{what}] 光标没画在输入框的框里"));
    let gap = f.x + f.w - cx;
    assert!(
        cx >= clip.x - 0.5 && (0.0..=14.0).contains(&gap),
        "[{what}] 光标在 {cx}，离右边线 {gap}（框 {f:?}）"
    );
    // 字的结尾（TextInput 的右边）在露出来的那一段里，光标左边 10 个像素里画着字
    // 不到 1 个像素的出入是字宽取整（字的首选宽比光标的位置多零点几个像素）
    assert!(
        t.x + t.w <= clip.x + clip.w + 1.0,
        "[{what}] 字的结尾 {} 在框外面（露出到 {}）",
        t.x + t.w,
        clip.x + clip.w
    );
    assert!(ink_between(r, &f, cx - 10.0, cx - 1.0), "[{what}] 光标左边没有字：最后打的那个字看不见");
    gap
}

/// 跟着滚、Home 和 End、往回删、点一下、选中、失去焦点。`pane` 里是示例插件，`other` 是另一块（点它让输入框失去焦点）。
fn scroll_checks(r: &mut Rig, pane: u64, other: Option<u64>, what: &str) {
    let dir = std::env::var_os("FINYARD_DUMP").map(PathBuf::from);
    clear_field(r, pane);
    let (f, clip, _) = field_parts(r, pane);
    // 一开始只打 5 个字时的样子，后面「往回删」拿来比
    ui_of(r).typing("aaaaa");
    r.spin(60);
    let five = field_pixels(r, &f);
    let mut gaps = vec![];
    // 再打 200 个，每 20 个看一次：字过了框以后，每次光标都要看得见
    for _ in 0..10 {
        ui_of(r).typing(&"a".repeat(20));
        r.spin(30);
        if field_parts(r, pane).2.w > clip.w + 1.0 {
            gaps.push(at_end(r, pane, &format!("{what} 打了 {} 个", ui_of(r).field(pane).len())));
        }
    }
    let total = ui_of(r).field(pane).len();
    assert!(total >= 200 && gaps.len() >= 3, "[{what}] 字没比输入框宽：{total} 个字，框 {}", clip.w);
    note(&format!(
        "RESULT {what} 跟着滚：框 {}×{}，露出 {} 宽；打到 {total} 个字，字宽 {:.0}；字过了框以后看了 {} 次，光标离右边线 {:?}",
        f.w,
        f.h,
        clip.w,
        field_parts(r, pane).2.w,
        gaps.len(),
        gaps.iter().map(|g| format!("{g:.1}")).collect::<Vec<_>>()
    ));
    if let Some(d) = &dir
        && what == "左右对半"
    {
        r.dump(d, "zj-field-long-light");
        line_edge(r, true, false);
    }
    // Home：第一个字看得见，光标在最左
    line_edge(r, false, false);
    r.spin(30);
    let (_, _, t) = field_parts(r, pane);
    let cx = cursor_x(r, &f).unwrap_or_else(|| panic!("[{what}] 按 Home 以后光标没画在框里"));
    assert!((t.x - clip.x).abs() < 0.5, "[{what}] 按 Home 以后字从 {} 开始，不是从 {} 开始", t.x, clip.x);
    assert!((cx - clip.x).abs() <= 2.0, "[{what}] 按 Home 以后光标在 {cx}，不在最左 {}", clip.x);
    assert!(ink_between(r, &f, clip.x + 1.0, clip.x + 10.0), "[{what}] 按 Home 以后第一个字没画出来");
    if let Some(d) = &dir
        && what == "左右对半"
    {
        r.dump(d, "zk-field-home-light");
        line_edge(r, false, false);
    }
    // 选中：先记下光标在结尾、没选中时的那一屏；再从开头选到结尾（光标到了结尾，滚到的是同一屏）。
    // 两屏比：露出字的那一段以外一个像素都不许变（选中的底色只画在框里）
    line_edge(r, true, false);
    r.spin(30);
    let end = r.ui().shot();
    line_edge(r, false, false);
    line_edge(r, true, true);
    r.spin(30);
    let sel = r.ui().shot();
    let k = r.scale;
    let (cx0, cx1) = ((clip.x * k) as usize, ((clip.x + clip.w) * k) as usize);
    let (cy0, cy1) = ((clip.y * k) as usize, ((clip.y + clip.h) * k) as usize);
    let inside_dark = (cy0..cy1)
        .map(|y| (cx0..cx1).filter(|&x| sel.px(x, y).iter().all(|c| *c < 0x50)).count())
        .max()
        .unwrap_or(0);
    // 比输入框那一横条（框上下各多 6，整个窗口宽）。动静条每 3 秒挪一格，不在这一条里
    let mut changed = 0usize;
    for y in (((f.y - 6.0) * k) as usize)..(((f.y + 38.0) * k) as usize) {
        for x in 0..sel.w {
            let in_clip = x >= cx0 && x < cx1 && y >= cy0 && y < cy1;
            if !in_clip && sel.px(x, y) != end.px(x, y) {
                changed += 1;
            }
        }
    }
    note(&format!(
        "RESULT {what} Home：字从露出那一段的最左开始，光标在最左；选中到结尾：框里一行最多 {inside_dark} 个墨色像素（露出 {} 个像素宽），框外面变了 {changed} 个像素",
        cx1 - cx0
    ));
    assert!(inside_dark as f32 >= (cx1 - cx0) as f32 * 0.9, "[{what}] 选中的底色没画满露出来的那一段");
    assert_eq!(changed, 0, "[{what}] 选中的底色画到框外面了");
    // End：取消选中，回到结尾，光标看得见
    line_edge(r, true, false);
    r.spin(30);
    at_end(r, pane, &format!("{what} 按 End"));
    // 点一下：滚到结尾时点输入框正中，打一个 X
    let (_, _, t) = field_parts(r, pane);
    let cw = (t.w - 1.0) / total as f32;
    let want = ((clip.cx() - t.x) / cw).round() as i64;
    let unscrolled = ((clip.cx() - clip.x) / cw).round() as i64;
    r.resume();
    ui_of(r).click(clip.cx(), clip.cy());
    ui_of(r).typing("X");
    r.spin(30);
    let got = ui_of(r).field(pane).find('X').expect("X 没打进去") as i64;
    note(&format!(
        "RESULT {what} 点一下：点在正中，X 插在第 {got} 个字后面；照滚了以后算是 {want}，照没滚算是 {unscrolled}"
    ));
    assert!((got - want).abs() <= 1, "[{what}] X 插在 {got}，点的位置是第 {want} 个字");
    assert!((got - unscrolled).abs() > 5, "[{what}] 这个场景分不出滚没滚");
    // 失去焦点：点别的分区，从头显示；再回来（Tab 把焦点交回来）打字，字插在原来光标的地方
    if let Some(o) = other {
        let before = ui_of(r).field(pane);
        let (ox, oy) = ui_of(r).content_point(o);
        r.resume();
        ui_of(r).click(ox, oy);
        r.spin(60);
        let (_, _, t) = field_parts(r, pane);
        assert!((t.x - clip.x).abs() < 0.5, "[{what}] 失去焦点以后字从 {} 开始，不是从头 {}", t.x, clip.x);
        assert!(cursor_x(r, &f).is_none(), "[{what}] 失去焦点以后还画着光标");
        assert!(ink_between(r, &f, clip.x + 1.0, clip.x + 10.0), "[{what}] 失去焦点以后第一个字没画出来");
        // 点回来：点在输入框正中。这时显示的是开头，点到的是开头那一屏里的字
        r.resume();
        ui_of(r).click(clip.cx(), clip.cy());
        ui_of(r).typing("Y");
        r.spin(30);
        let y = ui_of(r).field(pane).find('Y').expect("Y 没打进去") as i64;
        let cxy = cursor_x(r, &f).unwrap_or_else(|| panic!("[{what}] 点回来打字以后光标没画在框里"));
        note(&format!(
            "RESULT {what} 失去焦点：从头显示，不画光标；点回来（点正中）打 Y：插在第 {y} 个字后面（没滚时正中是第 {unscrolled} 个），光标在 {cxy:.0}，框里"
        ));
        assert!((y - unscrolled).abs() <= 1, "[{what}] 点回来以后 Y 插在 {y}，点的是第 {unscrolled} 个字");
        assert_eq!(ui_of(r).field(pane).len(), before.len() + 1);
        // 不点输入框、用 Tab 把焦点交回来：光标还在 Y 后面，打的 Z 紧跟着 Y，光标画在框里
        ui_of(r).click(ox, oy);
        r.spin(60);
        let c = content(r, pane);
        let g = greeting(r, pane).0;
        r.resume();
        ui_of(r).click(c.x + c.w - 4.0, g.cy());
        ui_of(r).tab();
        r.spin(30);
        ui_of(r).typing("Z");
        r.spin(30);
        let now = ui_of(r).field(pane);
        let z = now.find('Z').unwrap_or_else(|| panic!("[{what}] Tab 回来以后 Z 没打进去")) as i64;
        let cxz = cursor_x(r, &f).unwrap_or_else(|| panic!("[{what}] Tab 回来打字以后光标没画在框里"));
        note(&format!(
            "RESULT {what} 失去焦点后用 Tab 回来打 Z：插在第 {z} 个字后面（Y 在第 {y} 个），光标在 {cxz:.0}，框里"
        ));
        assert_eq!(z, y + 1, "[{what}] Tab 回来以后 Z 没紧跟在 Y 后面");
    }
    // 往回删到剩 5 个字：和一开始只打 5 个字时画出来的一样
    line_edge(r, true, false);
    let n = ui_of(r).field(pane).chars().count();
    for _ in 0..n {
        ui_of(r).key(Key::Backspace);
    }
    ui_of(r).typing("aaaaa");
    for _ in 0..40 {
        ui_of(r).typing("a");
    }
    r.spin(30);
    for _ in 0..40 {
        ui_of(r).key(Key::Backspace);
    }
    r.spin(60);
    assert_eq!(ui_of(r).field(pane), "aaaaa");
    let (_, _, t) = field_parts(r, pane);
    assert!((t.x - clip.x).abs() < 0.5, "[{what}] 删到 5 个字以后字从 {} 开始", t.x);
    let again = field_pixels(r, &f);
    let diff = five.chunks(3).zip(again.chunks(3)).filter(|(a, b)| a != b).count();
    note(&format!(
        "RESULT {what} 往回删到 5 个字：和一开始只打 5 个字时比，{} 个像素里差 {diff} 个",
        five.len() / 3
    ));
    assert_eq!(diff, 0, "[{what}] 删回 5 个字以后画出来的和一开始不一样");
}

/// 跟着滚（1 倍）：示例插件左右对半。含 Home 和 End、往回删、点一下、选中、失去焦点。
#[test]
#[ignore]
fn e_field_scroll() {
    let (mut r, p) = with_example("efield");
    scroll_checks(&mut r, p, Some(0), "左右对半");
    r.check_gap();
    r.finish();
}

/// 2 倍缩放下同样过。给了 FINYARD_DUMP 时存两张图。
#[test]
#[ignore]
fn e_field_scroll_2x() {
    let mut r = mrig("efield2");
    r.scale = 2.0;
    eup(&mut r);
    let p = r.split(0, true);
    put(&mut r, p);
    scroll_checks(&mut r, p, Some(0), "左右对半");
    r.check_gap();
    r.finish();
}

/// 分区正好 320×240 时同样过。
#[test]
#[ignore]
fn e_field_scroll_narrow() {
    let mut r = mrig("efieldn");
    r.win = (336.0, 256.0);
    std::fs::write(
        r.home.join("layout.json"),
        format!(r#"{{"version":1,"window":{{"w":336,"h":256}},"tree":{{"pane":0}},"panes":{{"0":{{"plugin":"{EX}"}}}},"focused":0}}"#),
    )
    .unwrap();
    r.open();
    r.until("示例插件出来", 8000, |r| r.ready_presented(0) == (true, true));
    let pr = ui_of(&r).pane_rect(0);
    assert_eq!((pr.w, pr.h), (320.0, 240.0));
    scroll_checks(&mut r, 0, None, "320×240");
    r.check_gap();
    r.finish();
}

/// 握手当中清单变坏、文件夹没了：回包是 failed 但不是出错，主程序不弹，插件管理要弹。各一共 1 条，来源是插件管理。
/// 任务 16：以前是检查程序看到进程起来了再去动文件夹，插件握手前睡 1 秒。主程序看到文件夹变化要 0.5 到 0.8 秒；
/// 机器一忙，检查程序晚看到进程，握手就先完成了。
/// 现在由插件自己在一起来、握手之前动自己的文件夹（`slowgone`、`slowbad`），之后不握手，等着被结束。
/// 这样动文件夹的时刻不再看检查程序抢不抢得到，主程序有整整 1.5 秒（握手的时限，host.rs 的 HANDSHAKE）去看到。
/// 不让插件睡得更久再握手：睡过 1.5 秒就成了「握手超时」，是出错，不是这一项要的情况。
fn fail_while_starting(name: &str, gone: bool, dump: Option<&str>) {
    let mut r = mrig(name);
    if dump.is_some() {
        r.scale = 2.0;
    }
    let role = if gone { "slowgone" } else { "slowbad" };
    install_raw(&r, &user(&r), "slow", &ui_toml("test.slow", "慢的", role), Some("ticker.slint"));
    std::fs::write(r.home.join("settings.json"), r#"{"plugins":{"test.slow":{"enabled":false,"dir":"slow"}}}"#).unwrap();
    eup(&mut r);
    wait_group(&mut r, 0, "慢的", "已停", 3000);
    click_switch(&mut r, 0, "慢的");
    r.until("插件管理弹了", 8000, |r| all_notes(r).iter().any(|n| n.0 == "插件管理"));
    r.spin(1500);
    let n = all_notes(&r);
    let st: Vec<String> = r.app(|a| {
        a.core
            .as_ref()
            .unwrap()
            .recs
            .values()
            .filter(|x| x["dir"] == "slow")
            .map(|x| x["state"].to_string())
            .collect()
    });
    note(&format!(
        "RESULT 握手当中{}：状态 {st:?}；通知条 {n:?}",
        if gone { "文件夹没了" } else { "清单变坏" }
    ));
    assert_eq!(n.len(), 1, "通知条不是 1 条：{n:?}");
    assert!(
        n[0].0 == "插件管理" && n[0].1 && n[0].2.contains("慢的") && n[0].2.contains("启用没成"),
        "{n:?}"
    );
    assert!(note_rect(&r, &n[0].2).is_some(), "通知条没画出来");
    if let (Some(name), Some(dir)) = (dump, std::env::var_os("FINYARD_DUMP").map(PathBuf::from)) {
        r.dump(&dir, name);
    }
    r.check_gap();
    r.finish();
}

#[test]
#[ignore]
fn e_fail_manifest() {
    fail_while_starting("efailm", false, None);
}

#[test]
#[ignore]
fn e_fail_gone() {
    fail_while_starting("efailg", true, None);
}

// ---------------- 任务 15 补一轮的追加：字太长不收；插件的界面文件不许直接用 TextInput ----------------

const TOO_LONG: &str = "太长了，这里放不下";
/// 字宽上限（逻辑像素），和元件库 TextField 的 max-text-width 一样。
const MAX_W: f32 = 8000.0;

/// 这个分区里「太长了」那一行（元件），看得见的那个。
fn hint(r: &Rig, pane: u64, text: &str) -> Option<Rect> {
    let u = ui_of(r);
    u.all(text)
        .into_iter()
        .filter(|e| u.in_pane(pane, e, false))
        .map(|e| Ui::rect(&e))
        .find(|rc| rc.w > 0.0 && rc.h > 0.0)
}

/// 输入框里排出来的字宽：TextInput 有字那么宽（加一个光标宽），框比字宽时是框宽。
fn text_w(r: &Rig, pane: u64) -> f32 {
    field_parts(r, pane).2.w
}

fn sent() -> u64 {
    crate::plugui::CB_SENT.get()
}

/// 太长不收：一批一批打汉字，打到 700 个。字宽不过 8000，多出来的没进去；说明看得见、整行在内容区里；被拒的那几次插件没收到回调。
#[test]
#[ignore]
fn e_too_long() {
    let (mut r, p) = with_example("elong");
    clear_field(&mut r, p);
    let c = content(&r, p);
    let (mut refused, mut quiet) = (0, true);
    let mut first_refused = None;
    for batch in 0..14 {
        let before_text = ui_of(&r).field(p);
        for _ in 0..50 {
            let (t0, s0) = (ui_of(&r).field(p), sent());
            ui_of(&r).typing("汉");
            let (t1, s1) = (ui_of(&r).field(p), sent());
            if t1 == t0 {
                refused += 1;
                first_refused.get_or_insert(t0.chars().count());
                quiet &= s1 == s0;
            } else {
                assert_eq!(s1, s0 + 1, "收下的那一次没发回调");
            }
        }
        r.spin(40);
        let w = text_w(&r, p);
        assert!(w <= MAX_W + 2.0, "第 {batch} 批以后字宽 {w}，超过 {MAX_W}");
        assert!(ui_of(&r).field(p).starts_with(&before_text), "收下的字被改了");
    }
    let n = ui_of(&r).field(p).chars().count();
    let w = text_w(&r, p);
    let h = hint(&r, p, TOO_LONG).expect("没有「太长了，这里放不下」");
    note(&format!(
        "RESULT 太长不收：打了 700 次，收下 {n} 个字（从第 {} 个起不收），字宽 {w:.0}（上限 {MAX_W}）；被拒 {refused} 次，插件收到回调 {}；说明在 {h:?}，内容区 {c:?}",
        first_refused.unwrap_or(0) + 1,
        if quiet { "0 次" } else { "有" }
    ));
    assert!(n < 700 && refused == 700 - n, "收下 {n} 个，被拒 {refused} 次");
    assert!(quiet, "被拒的那几次插件收到了回调");
    assert!(
        h.x >= c.x - 0.5 && h.y >= c.y - 0.5 && h.x + h.w <= c.x + c.w + 0.5 && h.y + h.h <= c.y + c.h + 0.5,
        "说明 {h:?} 不整行在内容区 {c:?} 里"
    );
    // 光标没乱跑：删一个字、打一个 X，X 接在结尾；光标在结尾、看得见
    let kept = ui_of(&r).field(p);
    ui_of(&r).key(Key::Backspace);
    ui_of(&r).typing("X");
    r.spin(30);
    let mut want: String = kept.clone();
    want.pop();
    want.push('X');
    assert_eq!(ui_of(&r).field(p), want, "被拒以后光标不在结尾");
    let (f, clip, _) = field_parts(&r, p);
    let cx = cursor_x(&r, &f).expect("打了 X 以后光标没画在框里");
    assert!(cx >= clip.x && cx <= clip.x + clip.w, "光标在 {cx}，不在露出来的那一段 {clip:?} 里");
    assert!(ink_between(&r, &f, cx - 10.0, cx - 1.0), "光标左边没有字：X 看不见");
    note(&format!(
        "RESULT 被拒以后删一个打 X：X 接在结尾，光标在 {cx:.0}（露出到 {:.0}），X 看得见",
        clip.x + clip.w
    ));
    r.check_gap();
    r.finish();
}

/// 一次很多：一次打进 5000 个汉字。主程序不崩，输入框里还是之前的字，有那一行说明。
fn once_many(name: &str, k: f32) {
    let mut r = mrig(name);
    r.scale = k;
    eup(&mut r);
    let p = r.split(0, true);
    put(&mut r, p);
    clear_field(&mut r, p);
    ui_of(&r).typing("之前");
    let s0 = sent();
    r.resume();
    ui_of(&r).key("汉".repeat(5000));
    r.spin(200);
    let now = ui_of(&r).field(p);
    let h = hint(&r, p, TOO_LONG);
    note(&format!(
        "RESULT {k} 倍 一次打进 5000 个汉字：主程序活着，输入框里是「{now}」，说明 {}，插件收到回调 {} 次",
        if h.is_some() { "看得见" } else { "没有" },
        sent() - s0
    ));
    assert_eq!(now, "之前");
    assert!(h.is_some(), "没有那一行说明");
    assert_eq!(sent(), s0, "被拒的那一次发了回调");
    // 光标没乱跑：再打一个 X，接在「之前」后面，光标画在框里
    ui_of(&r).typing("X");
    r.spin(30);
    assert_eq!(ui_of(&r).field(p), "之前X", "被拒以后光标不在结尾");
    let (f, _, _) = field_parts(&r, p);
    assert!(cursor_x(&r, &f).is_some(), "光标没画在框里");
    r.check_gap();
    r.finish();
}

#[test]
#[ignore]
fn e_too_long_once() {
    once_many("eonce1", 1.0);
}

#[test]
#[ignore]
fn e_too_long_once_2x() {
    once_many("eonce2", 2.0);
}

/// 上限以内随便动（2 倍缩放）：打到差一点到上限，Home、End、选中全部、点正中、拖着选、删掉选中的。
/// 每一步之后主程序都活着，输入框露出字的那一段以外，画面和打字以前一个像素都不差（字、光标、选中的底色都在框里）。
#[test]
#[ignore]
fn e_long_ops() {
    let mut r = mrig("elongops");
    r.scale = 2.0;
    eup(&mut r);
    let p = r.split(0, true);
    put(&mut r, p);
    clear_field(&mut r, p);
    let (f, clip, _) = field_parts(&r, p);
    r.spin(60);
    let base = r.ui().shot();
    // 一次 500 个，再一个一个打到被拒，退一个：差一点到上限
    ui_of(&r).key("汉".repeat(500));
    loop {
        let n = ui_of(&r).field(p).chars().count();
        ui_of(&r).typing("汉");
        if ui_of(&r).field(p).chars().count() == n {
            break;
        }
    }
    ui_of(&r).key(Key::Backspace);
    let n = ui_of(&r).field(p).chars().count();
    let w = text_w(&r, p);
    assert!(hint(&r, p, TOO_LONG).is_none(), "收下了一次改动，说明还在");
    // 比的是输入框那一横条（框上下各多 6，整个窗口宽），露出字的那一段除外。动静条跟着打字变，不在这一条里
    let k = r.scale;
    let (cx0, cx1) = ((clip.x * k) as usize, ((clip.x + clip.w) * k) as usize);
    let (cy0, cy1) = ((clip.y * k) as usize, ((clip.y + clip.h) * k) as usize);
    let (by0, by1) = (((f.y - 6.0) * k) as usize, ((f.y + 38.0) * k) as usize);
    let outside = |r: &mut Rig, step: &str| {
        r.spin(60);
        let s = r.ui().shot();
        let mut changed = 0usize;
        for y in by0..by1 {
            for x in 0..s.w {
                let in_clip = x >= cx0 && x < cx1 && y >= cy0 && y < cy1;
                if !in_clip && s.px(x, y) != base.px(x, y) {
                    changed += 1;
                }
            }
        }
        let cur = cursor_x(r, &f).map_or("没画".into(), |x| format!("{x:.0}"));
        note(&format!(
            "RESULT 上限以内 {step}：主程序活着；输入框那一横条里露出那一段以外变了 {changed} 个像素；光标 {cur}（光标会闪，没画不算错）"
        ));
        assert_eq!(changed, 0, "[{step}] 框外面有东西变了");
    };
    outside(&mut r, &format!("打到 {n} 个字（字宽 {w:.0}）"));
    line_edge(&r, false, false);
    outside(&mut r, "Home");
    line_edge(&r, true, false);
    outside(&mut r, "End");
    ui_of(&r)
        .window
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: Key::Control.into() });
    ui_of(&r).key("a");
    ui_of(&r)
        .window
        .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: Key::Control.into() });
    outside(&mut r, "选中全部（Cmd+A）");
    r.resume();
    ui_of(&r).click(clip.cx(), clip.cy());
    outside(&mut r, "点正中");
    // 拖着选：从正中拖到框的左边外面（会往左滚）
    let u = ui_of(&r);
    u.press(clip.cx(), clip.cy());
    for i in 1..=10 {
        u.move_to(clip.cx() - (clip.w / 2.0 + 40.0) * i as f32 / 10.0, clip.cy());
    }
    u.release(clip.x - 40.0, clip.cy());
    outside(&mut r, "拖着选到左边外面");
    let before = ui_of(&r).field(p).chars().count();
    ui_of(&r).key(Key::Backspace);
    let after = ui_of(&r).field(p).chars().count();
    outside(&mut r, &format!("删掉选中的（{before} → {after} 个字）"));
    assert!(after + 1 < before, "拖着选没选中东西");
    r.check_gap();
    r.finish();
}

/// 插件设进来的：插件经属性把 1 万个汉字设给输入框的 text。主程序不崩；输入框里不是那 1 万个字；有那一行说明；之后人照常能打字、能打招呼。
#[test]
#[ignore]
fn e_long_set() {
    let mut r = Rig::new("elongset");
    r.install("longset", "test.longset", &["longset"], "longset.slint");
    r.open();
    r.act(Action::Enable, "test.longset");
    r.pick(0, "test.longset");
    r.until("longset 的界面出来", 5000, |r| {
        r.ready_presented(0) == (true, true) && r.app(|a| a.pane_ui(0)) == 1
    });
    ui_of(&r).type_into(0, "先有");
    r.spin(200);
    let b = Ui::rect(&ui_of(&r).in_inst(0, "塞很多字"));
    r.resume();
    ui_of(&r).click(b.cx(), b.cy());
    r.until("说明出来", 3000, |r| hint(r, 0, TOO_LONG).is_some());
    r.spin(300);
    let now = ui_of(&r).field(0);
    note(&format!(
        "RESULT 插件设进来 1 万个汉字：主程序活着；输入框里 {} 个字（「{}」），说明看得见",
        now.chars().count(),
        now.chars().take(10).collect::<String>()
    ));
    assert_ne!(now.chars().count(), 10_000);
    assert_eq!(now, "先有", "输入框里不是设进来以前的字");
    assert!(text_w(&r, 0) <= MAX_W + 2.0);
    // 之后照常打字、打招呼
    ui_of(&r).type_into(0, "后来");
    r.spin(100);
    assert!(hint(&r, 0, TOO_LONG).is_none(), "收下了一次改动，说明还在");
    let g = Ui::rect(&ui_of(&r).in_inst(0, "打个招呼"));
    r.resume();
    ui_of(&r).click(g.cx(), g.cy());
    let want = format!("你好，{}。", ui_of(&r).field(0));
    r.until("打了招呼", 3000, |r| !ui_of(r).all(&want).is_empty());
    note(&format!("RESULT 之后打字、打招呼照常：「{want}」"));
    r.check_gap();
    r.finish();
}

/// 说明会消失：太长被拒以后，删掉几个字再打一个，说明没了。另试：被拒以后点别的分区，说明没了。
#[test]
#[ignore]
fn e_long_hint_clears() {
    let (mut r, p) = with_example("ehint");
    clear_field(&mut r, p);
    ui_of(&r).typing("前");
    ui_of(&r).key("汉".repeat(2000));
    r.spin(60);
    assert!(hint(&r, p, TOO_LONG).is_some(), "没有说明");
    ui_of(&r).key(Key::Backspace);
    r.spin(60);
    let after_delete = hint(&r, p, TOO_LONG).is_none();
    ui_of(&r).typing("一");
    r.spin(60);
    let after_one = hint(&r, p, TOO_LONG).is_none();
    note(&format!(
        "RESULT 被拒以后删一个字：说明{}；再打一个：说明{}",
        if after_delete { "没了" } else { "还在" },
        if after_one { "没了" } else { "还在" }
    ));
    assert!(after_delete && after_one, "收下了改动，说明还在");
    // 另试：被拒以后点别的分区
    ui_of(&r).key("汉".repeat(2000));
    r.spin(60);
    assert!(hint(&r, p, TOO_LONG).is_some(), "第二次没有说明");
    let (ox, oy) = ui_of(&r).content_point(0);
    r.resume();
    ui_of(&r).click(ox, oy);
    r.spin(100);
    let gone = hint(&r, p, TOO_LONG).is_none();
    note(&format!("RESULT 被拒以后点别的分区：说明{}", if gone { "没了" } else { "还在" }));
    assert!(gone, "失去焦点以后说明还在");
    r.check_gap();
    r.finish();
}

/// 调用方的错优先：调用方设了 error 时太长被拒，显示的是调用方那一句。
#[test]
#[ignore]
fn e_long_caller_error() {
    let mut r = Rig::new("elongerr");
    r.install("longset", "test.longset", &["longset"], "longset.slint");
    r.open();
    r.act(Action::Enable, "test.longset");
    r.pick(0, "test.longset");
    r.until("longset 的界面出来", 5000, |r| {
        r.ready_presented(0) == (true, true) && r.app(|a| a.pane_ui(0)) == 1
    });
    let mine = "调用方的错：不要打「错」字";
    ui_of(&r).type_into(0, "错");
    r.until("调用方的错出来", 3000, |r| hint(r, 0, mine).is_some());
    ui_of(&r).key("汉".repeat(2000));
    r.spin(200);
    let (ours, theirs) = (hint(&r, 0, TOO_LONG).is_some(), hint(&r, 0, mine).is_some());
    note(&format!(
        "RESULT 调用方设了 error 时太长被拒：显示调用方那一句 {theirs}，显示「太长了」{ours}；输入框里「{}」",
        ui_of(&r).field(0)
    ));
    assert!(theirs && !ours, "显示的不是调用方那一句");
    assert_eq!(ui_of(&r).field(0), "错");
    r.check_gap();
    r.finish();
}

/// 直接用 TextInput 的插件（E6 第 7 条）：启用以后它那块分区显示界面文件有错，原因里有那句话和行、列；它的进程没起。
/// `inherits TextInput`、`StyledText`、`Tooltip` 各试一个。任务 18 加了名字后面跟注释的几种写法、会开弹出层的元件。
#[test]
#[ignore]
fn e_banned_elements() {
    let cases = [
        ("bad-textinput", "不能直接用 TextInput，请用元件库的 TextField", "ui/main.slint:6:"),
        ("bad-inherits-textinput", "不能直接用 TextInput，请用元件库的 TextField", "ui/main.slint:4:"),
        ("bad-styledtext", "不能用 StyledText", "ui/main.slint:6:"),
        ("bad-tooltip", "不能用 Tooltip", "ui/main.slint:6:"),
        // 任务 18：名字后面跟注释（审查 4-1）、会开弹出层的元件（E6 第 8 条）
        ("bad-textinput-block-comment", "不能直接用 TextInput", "ui/main.slint:6:"),
        ("bad-textinput-line-comment", "不能直接用 TextInput", "ui/main.slint:6:"),
        ("bad-textinput-tight-comment", "不能直接用 TextInput", "ui/main.slint:6:"),
        ("bad-inherits-textinput-comment", "不能直接用 TextInput", "ui/main.slint:4:"),
        ("bad-popupwindow", "不能用 PopupWindow", "ui/main.slint:6:"),
        ("bad-contextmenuarea", "不能用 ContextMenuArea", "ui/main.slint:6:"),
        ("bad-menubar", "不能用 MenuBar", "ui/main.slint:5:"),
        ("bad-systemtrayicon", "不能用 SystemTrayIcon", "ui/main.slint:6:"),
    ];
    let mut r = Rig::new("ebanned");
    let src = crate::uitest::repo().join("crates/finyard-app/tests/plugui");
    for (i, (dir, _, _)) in cases.iter().enumerate() {
        r.install(dir, &format!("test.ban{i}"), &["form"], "form.slint");
        std::fs::copy(src.join(dir).join("ui/main.slint"), r.home.join("plugins").join(dir).join("ui/main.slint")).unwrap();
    }
    r.open();
    for (i, (dir, msg, at)) in cases.iter().enumerate() {
        let id = format!("test.ban{i}");
        r.act(Action::Enable, &id);
        r.pick(0, &id);
        r.until(&format!("{dir} 显示界面文件有错"), 3000, |r| r.app(|a| a.pane_ui(0)) == 2);
        r.spin(500);
        let text = ui_of(&r).chrome(0).note.to_string();
        let procs = ps_tagged(&r.tag).iter().filter(|(_, c)| c.contains(&format!("plugins/{dir}/"))).count();
        note(&format!(
            "RESULT {dir}：状态 {}，进程 {procs} 个；分区里写着「{}」",
            r.state(&id),
            text.lines().next().unwrap_or("")
        ));
        assert_eq!(r.state(&id), "error");
        assert!(r.rec(&id)["pid"].is_null(), "{dir} 有进程号");
        assert_eq!(procs, 0, "{dir} 的进程起来了");
        assert!(text.contains(msg) && text.contains(at), "{dir}：分区里的原因不对：{text}");
    }
    // 负载 10 以上时这一项量到过 70 ms（第 2 步工序 3 的报告）：同时量底噪，机器忙得这个进程排不上时作废重跑，不放宽 50 ms
    r.check_gap();
    r.finish();
}

/// 补一轮的四张图：字比输入框宽、按了 Home（都在 e_field_scroll_2x 里存）、动作没成、太长被拒。由 `FINYARD_DUMP=<目录> scripts/wiring.sh` 跑。
#[test]
#[ignore]
fn e_dump_fix1() {
    let Some(dir) = std::env::var_os("FINYARD_DUMP").map(PathBuf::from) else {
        note("没给 FINYARD_DUMP，不存图");
        return;
    };
    e_field_scroll_2x();
    fail_while_starting("edumpf", false, Some("zl-action-failed-light"));
    let mut r = mrig("edumpl");
    r.scale = 2.0;
    eup(&mut r);
    let p = r.split(0, true);
    put(&mut r, p);
    clear_field(&mut r, p);
    ui_of(&r).typing("finyard");
    ui_of(&r).key("汉".repeat(2000));
    r.spin(100);
    assert!(hint(&r, p, TOO_LONG).is_some());
    r.dump(&dir, "zm-too-long-light");
    r.finish();
    note("RESULT 存图 4 张");
}
