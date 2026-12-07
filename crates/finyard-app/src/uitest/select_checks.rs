//! `SelectText` 离屏检查：验证只读、可选中、可复制的多行文字元件与大尺寸渲染稳定性。
//! 不开窗口、不起插件进程：在离屏窗口里加载 `crates/finyard-app/tests/select_text/` 作为测试界面放入分区 0。
//! 复制仅写入离屏测试剪贴板（`uitest::CLIPBOARD`），不触碰系统剪贴板。
//! 性能与长文本压测项标为 `ignore`，可按需单独运行。
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::Rgb565Pixel;
use slint::{Model, ModelRc, VecModel};
use slint_interpreter::{ComponentInstance, Struct, Value};

use super::*;
use crate::plugui;

fn p7(s: &str) {
    println!("P7 {s}");
}

fn proto() -> PathBuf {
    repo().join("crates/finyard-app/tests/select_text")
}

fn env_num(k: &str, d: usize) -> usize {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// 汉字和字母混排，`n` 个字（按 char 数），每 200 个字左右一个换行（像分了段）。
fn mixed(n: usize, seed: usize) -> String {
    const PAT: &str = "这是一段回答，里面有中文也有 English words 混在一起；第二句讲 cargo test 跑过了没有。";
    let pat: Vec<char> = PAT.chars().collect();
    let mut s = String::with_capacity(n * 3);
    for i in 0..n {
        if i > 0 && i % 200 == 0 {
            s.push('\n');
        } else {
            s.push(pat[(i + seed) % pat.len()]);
        }
    }
    s
}

/// 一行等宽的代码，`n` 个字，没有换行。
fn code_line(n: usize) -> String {
    const PAT: &str = "let value = compute(input, 42); ";
    PAT.chars().cycle().take(n).collect()
}

fn block(text: &str, mono: bool) -> Value {
    Value::Struct(Struct::from_iter([
        ("text".to_string(), Value::String(text.into())),
        ("mono".to_string(), Value::Bool(mono)),
    ]))
}

fn footprint() -> u64 {
    finyard_core::procinfo::footprint(std::process::id() as i32).expect("读不到自己的内存")
}

fn mb(b: u64) -> f64 {
    b as f64 / 1024.0 / 1024.0
}

/// 一个离屏窗口，分区 0 放原型的界面。`panes` 是把窗口横着切成几块（越多分区越窄）。
struct P {
    u: Ui,
    msgs: Rc<VecModel<Value>>,
    scale: f32,
    buf: Vec<Rgb565Pixel>,
}

impl P {
    fn open(scale: f32, dark: bool, panes: usize) -> P {
        let home = std::env::temp_dir().join(format!("fy-p7-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let id = if dark { "finyard.dark" } else { "finyard.light" };
        let saved = crate::layout::Saved {
            window: (W, H),
            tree: crate::layout::Node::Leaf(0),
            focused: 0,
            panes: Default::default(),
        };
        let mut u = Ui::open_at(home.clone(), theme_of(id), saved, scale);
        u.home = Some(home);
        for i in 1..panes {
            assert!(u.app(|a| a.split(i as u64 - 1, true)));
        }
        let ms = u.app(|a| a.load_ui(0, &proto())).unwrap_or_else(|e| panic!("原型界面编不过：{e:?}"));
        p7(&format!("编原型界面 {ms:.1} ms"));
        u.shot();
        let msgs = Rc::new(VecModel::<Value>::default());
        let p = P {
            u,
            msgs: msgs.clone(),
            scale,
            buf: vec![Rgb565Pixel(0); (W * scale * H * scale) as usize],
        };
        p.inst().set_global_property("Bridge", "msgs", Value::Model(ModelRc::from(msgs))).unwrap();
        p
    }

    fn inst(&self) -> ComponentInstance {
        plugui::instance_of(0).expect("分区 0 里没有原型的界面")
    }

    /// 画一整帧（和 Rig 一样画进缓冲），返回用了多久。
    fn frame(&mut self) -> Duration {
        let t = Instant::now();
        slint::platform::update_timers_and_animations();
        self.u.window.request_redraw();
        let stride = (W * self.scale) as usize;
        let buf = &mut self.buf;
        self.u.window.draw_if_needed(|r| {
            r.render(buf, stride);
        });
        t.elapsed()
    }

    fn texts(&self) -> Vec<ElementHandle> {
        self.u.typed(0, "SelectText", true)
    }

    /// 第 i 条消息的 SelectText（按位置从上到下，只算造出来的）。
    fn msg_rect(&self, i: usize) -> Rect {
        let mut v: Vec<Rect> = self.texts().iter().map(Ui::rect).collect();
        v.sort_by(|a, b| a.y.total_cmp(&b.y));
        v[i]
    }

    fn list_rect(&self) -> Rect {
        Ui::rect(&self.u.typed(0, "ListView", false)[0])
    }

    fn ctrl(&self, k: &str) {
        let c: slint::SharedString = slint::platform::Key::Control.into();
        self.u.window.dispatch_event(WindowEvent::KeyPressed { text: c.clone() });
        self.u.key(k);
        self.u.window.dispatch_event(WindowEvent::KeyReleased { text: c });
        self.u.pump();
    }

    fn drag(&self, x0: f32, y0: f32, x1: f32, y1: f32) {
        self.u.press(x0, y0);
        for i in 1..=8 {
            let f = i as f32 / 8.0;
            self.u.move_to(x0 + (x1 - x0) * f, y0 + (y1 - y0) * f);
        }
        self.u.release(x1, y1);
    }

    fn clipboard() -> Option<String> {
        CLIPBOARD.with(|b| b.borrow()[0].clone())
    }

    fn clear_clipboard() {
        CLIPBOARD.with(|b| *b.borrow_mut() = [None, None]);
    }

    /// ⌘C 以后剪贴板上的字。
    fn copy(&self) -> String {
        P::clear_clipboard();
        self.ctrl("c");
        P::clipboard().unwrap_or_default()
    }
}

fn ink(dark: bool) -> [u8; 3] {
    let t = theme_of(if dark { "finyard.dark" } else { "finyard.light" });
    let c = t.color("ink").unwrap();
    [(c >> 16) as u8, (c >> 8) as u8, c as u8]
}

// ---------------- 1 选中、复制、颜色 ----------------

#[test]
#[ignore]
fn p_copy() {
    // 同一个进程里开第二个窗口时插件界面找不到（离屏底座的限制），深色另起一个进程跑：P7_DARK=1
    {
        let dark = env_num("P7_DARK", 0) == 1;
        let m = if dark { "深色" } else { "浅色" };
        let mut p = P::open(SCALE, dark, 1);
        let a = mixed(600, 0);
        let b = mixed(300, 7);
        p.msgs.push(block(&a, false));
        p.msgs.push(block(&b, false));
        p.frame();
        let r = p.msg_rect(0);
        // 第一行从最左拖到 300 像素处
        p.drag(r.x + 0.5, r.y + 12.0, r.x + 300.0, r.y + 12.0);
        let sel = CLIPBOARD.with(|c| c.borrow()[1].clone()).unwrap_or_default();
        let got = p.copy();
        p7(&format!(
            "{m} 拖选第一行 300 像素：⌘C 拿到 {} 个字「{}」；松开鼠标时放进「选中剪贴板」的 {} 个字",
            got.chars().count(),
            got,
            sel.chars().count()
        ));
        assert!(
            !got.is_empty() && a.starts_with(&got) && got.chars().count() < 60,
            "{m} 拖选复制出来的不对：{got:?}"
        );
        p.ctrl("a");
        let all = p.copy();
        p7(&format!("{m} ⌘A ⌘C：{} 个字，和第一条一样：{}", all.chars().count(), all == a));
        assert_eq!(all, a, "{m} 全选复制不是整条");
        let s = p.u.shot();
        let c = s.pixels();
        let k = ink(dark);
        let has_ink = (0..200).any(|dx| s.at(r.x + 2.0 + dx as f32, r.y + 12.0) == k);
        p7(&format!(
            "{m} 全选以后：彩色像素 {}，底色 {} 种，第一行有墨色的选中底：{has_ink}",
            c.colored, c.big_colors
        ));
        assert_eq!(c.colored, 0, "{m} 全选以后有彩色：{c:?}");
        assert!(has_ink, "{m} 全选以后没有墨色的选中底");
        if let Some(d) = std::env::var_os("P7_DUMP") {
            s.save(&PathBuf::from(d).join(format!("p7-copy-{}.png", if dark { "dark" } else { "light" })));
        }
    }
}

// ---------------- 2、3 长回答、代码块：崩不崩 ----------------

/// P7_N 个字，P7_SCALE 倍，P7_PANES 块分区（1 是整宽），P7_MONO=1 是一行代码块。
#[test]
#[ignore]
fn p_long() {
    let n = env_num("P7_N", 1000);
    let scale = env_num("P7_SCALE", 2) as f32;
    let panes = env_num("P7_PANES", 1);
    let mono = env_num("P7_MONO", 0) == 1;
    let what = format!("{} {n} 字 {scale} 倍 {panes} 块", if mono { "代码一行" } else { "正文" });
    let mut p = P::open(scale, false, panes);
    let text = if mono { code_line(n) } else { mixed(n, 0) };
    p.frame();
    // 第一次显示：放进列表、排版、画一帧
    let t = Instant::now();
    p.msgs.push(block(&text, mono));
    let f = p.frame();
    let first = t.elapsed();
    let again = p.frame();
    let r = p.msg_rect(0);
    let lr = p.list_rect();
    p7(&format!(
        "{what}：第一次显示 {:.1} ms（其中画 {:.1} ms），再画一帧 {:.1} ms；元件 {:.0}×{:.0}，物理像素 {:.0}×{:.0}；列表框 {:.0}×{:.0}",
        first.as_secs_f64() * 1e3,
        f.as_secs_f64() * 1e3,
        again.as_secs_f64() * 1e3,
        r.w,
        r.h,
        r.w * scale,
        r.h * scale,
        lr.w,
        lr.h
    ));
    // 点进去拿焦点，⌘A，画一帧
    p.u.click(r.x + 5.0, r.y + 10.0);
    p.ctrl("a");
    let t = Instant::now();
    p.frame();
    p7(&format!("{what}：全选以后画一帧 {:.1} ms，没崩", t.elapsed().as_secs_f64() * 1e3));
    // 滚到最底下（选中底色在元件里很靠下的那几行），再画
    p.u.scroll(lr.cx(), lr.cy(), -1.0e6);
    let t = Instant::now();
    p.frame();
    let r2 = p.msg_rect(0);
    p7(&format!(
        "{what}：滚到底（元件上边在 {:.0}，看得见的是它物理像素 {:.0} 往下那段）画一帧 {:.1} ms，没崩",
        r2.y,
        (lr.y - r2.y) * scale,
        t.elapsed().as_secs_f64() * 1e3
    ));
    let all = p.copy();
    // 光标：没有选中时点一下会放一个光标（只读的也有）。光标不按看得见的那段裁，先转 16 位再裁。
    // 滚回顶上点第一行（光标在元件最上面），再滚到底画一帧：光标离窗口很远
    p.u.scroll(lr.cx(), lr.cy(), 1.0e6);
    p.frame();
    let r3 = p.msg_rect(0);
    // 光标画出来了没有：点之前、点之后各存一张，数点的地方附近变了的像素（选中已经收掉，变的只有光标）
    p.u.click(r3.x + 300.0, r3.y + 10.0);
    p.frame();
    let before = p.u.shot();
    p.u.click(r3.x + 5.0, r3.y + 10.0);
    p.frame();
    let s0 = p.u.shot();
    let mut inkpx = 0;
    for dy in 0..48 {
        for dx in 0..40 {
            let (x, y) = ((r3.x * scale) as usize + dx, (r3.y * scale) as usize + dy);
            if before.px(x, y) != s0.px(x, y) {
                inkpx += 1;
            }
        }
    }
    p7(&format!("{what}：点第一行以后，点的地方附近变了的像素 {inkpx} 个（光标画出来了就不是 0）"));
    p.u.scroll(lr.cx(), lr.cy(), -1.0e6);
    let t = Instant::now();
    p.frame();
    let r4 = p.msg_rect(0);
    p7(&format!(
        "{what}：点第一行放光标、滚到底（光标在窗口外 {:.0} 物理像素）画一帧 {:.1} ms，没崩",
        (lr.y - r4.y) * scale,
        t.elapsed().as_secs_f64() * 1e3
    ));
    p7(&format!("{what}：⌘C 拿到 {} 个字，和原文一样：{}", all.chars().count(), all == text));
    assert_eq!(all, text);
    let s = p.u.shot();
    if let Some(d) = std::env::var_os("P7_DUMP") {
        s.save(&PathBuf::from(d).join(format!("p7-long-{}-{n}-{}x-{panes}.png", if mono { "mono" } else { "text" }, scale as u32)));
    }
    p7(&format!("{what}：结束，没崩"));
}

// ---------------- 4 一边出字一边选 ----------------

#[test]
#[ignore]
fn p_stream() {
    let secs = env_num("P7_SECS", 30) as u64;
    let mut p = P::open(SCALE, false, 1);
    let a = mixed(800, 0);
    p.msgs.push(block(&a, false));
    p.msgs.push(block("好的，我来看一下。", false));
    p.frame();
    let r = p.msg_rect(0);
    // 第二行选一段
    p.drag(r.x + 40.0, r.y + 36.0, r.x + 400.0, r.y + 60.0);
    let sel = p.copy();
    p7(&format!("选中前一条里的 {} 个字：「{sel}」", sel.chars().count()));
    assert!(!sel.is_empty());
    // P7_START：最后一条一开始就有这么多字（量长回答边出字边排版要多久）
    let mut last = mixed(env_num("P7_START", 10), 3);
    let start = Instant::now();
    let mut next = start;
    let (mut appends, mut rounds) = (0, 0);
    let mut gap = Duration::ZERO;
    let mut work_max = Duration::ZERO;
    let mut prev = Instant::now();
    let end = start + Duration::from_secs(secs);
    while Instant::now() < end {
        let t = Instant::now();
        gap = gap.max(t - prev);
        prev = t;
        if t >= next {
            last.push_str(&mixed(10, appends));
            p.msgs.set_row_data(1, block(&last, false));
            appends += 1;
            next += Duration::from_millis(50);
        }
        p.frame();
        work_max = work_max.max(t.elapsed());
        rounds += 1;
        std::thread::sleep(Duration::from_millis(4));
    }
    let lr = p.list_rect();
    let got = p.copy();
    p7(&format!(
        "{secs} 秒追加 {appends} 次（每次 10 个字，最后一条 {} 个字），转了 {rounds} 轮；两轮之间最长 {:.1} ms，一轮自己最长 {:.1} ms",
        last.chars().count(),
        gap.as_secs_f64() * 1e3,
        work_max.as_secs_f64() * 1e3
    ));
    p7(&format!("追加完再 ⌘C：「{got}」，和选中时一样：{}；列表框高 {:.0}", got == sel, lr.h));
    assert_eq!(got, sel, "一边出字，前面那条的选中丢了");
    assert!(appends as u64 >= secs * 20 - 2);
    assert!(gap <= Duration::from_millis(50), "两轮之间最长 {gap:?}");
}

// ---------------- 5 500 条消息 ----------------

fn fill(p: &P, n: usize) {
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        if i % 7 == 3 {
            v.push(block(&format!("{}\n{}\n{}", code_line(60), code_line(48), code_line(72)), true));
        } else {
            v.push(block(&mixed(40 + (i * 37) % 400, i), false));
        }
    }
    p.msgs.set_vec(v);
}

/// 从顶滚到底，每轮滚 `step`。返回 (两轮之间最长, 一轮最长, 造出最多比看得见多几个, 轮数)。
fn scroll_through(p: &mut P, n: usize) -> (Duration, Duration, i64, usize) {
    let lr = p.list_rect();
    let (mut gap, mut work) = (Duration::ZERO, Duration::ZERO);
    let mut extra = i64::MIN;
    let mut rounds = 0;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut prev = Instant::now();
    loop {
        let t = Instant::now();
        gap = gap.max(t - prev);
        p.u.window.dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(lr.cx(), lr.cy()),
            delta_x: 0.0,
            delta_y: -150.0,
        });
        p.frame();
        work = work.max(t.elapsed());
        rounds += 1;
        // 测试自己数元件的时间不算
        let c0 = Instant::now();
        let all = p.u.typed(0, "Msg", true);
        let made = all.len() as i64;
        let vis = all.iter().map(Ui::rect).filter(|e| e.y + e.h > lr.y && e.y < lr.y + lr.h).count() as i64;
        extra = extra.max(made - vis);
        let at_end = all.iter().any(|e| e.accessible_value().as_deref() == Some(&(n - 1).to_string()))
            && all.iter().map(Ui::rect).any(|e| (e.y + e.h - (lr.y + lr.h)).abs() < 1.0);
        if at_end {
            break;
        }
        assert!(Instant::now() < deadline, "120 秒没滚到底");
        // 下一轮的间隔从这一轮开始算，扣掉数元件的时间
        prev = t + c0.elapsed();
        std::thread::sleep(Duration::from_millis(4));
    }
    (gap, work, extra, rounds)
}

#[test]
#[ignore]
fn p_list500() {
    let mut p = P::open(SCALE, false, 1);
    for _ in 0..3 {
        p.frame();
    }
    let m0 = footprint();
    let mut at = vec![];
    for n in [100usize, 500] {
        fill(&p, n);
        p.frame();
        let lr = p.list_rect();
        p.u.scroll(lr.cx(), lr.cy(), 1.0e6);
        p.frame();
        let (gap, work, extra, rounds) = scroll_through(&mut p, n);
        for _ in 0..3 {
            p.frame();
        }
        let m = footprint();
        at.push((n, m));
        p7(&format!(
            "{n} 条：从顶滚到底 {rounds} 轮，两轮之间最长 {:.1} ms，一轮自己最长 {:.1} ms；造出的行最多比看得见的多 {extra} 个；内存 {:.1} MB（起点 {:.1} MB）",
            gap.as_secs_f64() * 1e3,
            work.as_secs_f64() * 1e3,
            mb(m),
            mb(m0)
        ));
        assert!(gap <= Duration::from_millis(50), "{n} 条：两轮之间最长 {gap:?}");
        assert!(extra <= 4, "{n} 条：造出的行比看得见的多 {extra} 个");
    }
    let per = (at[1].1 as f64 - at[0].1 as f64) / 400.0;
    p7(&format!("每多一条消息内存多 {:.0} 字节（{:.1} KB）：100 条到 500 条之间算", per, per / 1024.0));
}

// ---------------- 6 焦点 ----------------

#[test]
#[ignore]
fn p_focus() {
    let mut p = P::open(SCALE, false, 1);
    p.msgs.push(block(&mixed(400, 0), false));
    p.frame();
    let sent = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let s2 = sent.clone();
    p.inst()
        .set_global_callback("Bridge", "sent", move |args| {
            if let Some(Value::String(s)) = args.first() {
                s2.borrow_mut().push(s.to_string());
            }
            Value::Void
        })
        .unwrap();
    let r = p.msg_rect(0);
    p.drag(r.x + 0.5, r.y + 12.0, r.x + 200.0, r.y + 12.0);
    let sel = p.copy();
    // 选着字的时候按键：落到哪
    p.u.typing("xy");
    p.u.key(slint::platform::Key::Return);
    let after = p.copy();
    p7(&format!(
        "选着字时打 xy、按回车：输入框里「{}」，发出 {:?}，回答里的选中还在：{}",
        p.u.field(0),
        sent.borrow(),
        after == sel
    ));
    assert!(sent.borrow().is_empty());
    // 点输入框打字
    p.u.type_into(0, "abc");
    p7(&format!("点输入框打 abc：输入框里「{}」", p.u.field(0)));
    assert_eq!(p.u.field(0), "abc");
    p.u.key(slint::platform::Key::Return);
    p7(&format!("再按回车：发出 {:?}", sent.borrow()));
    assert_eq!(*sent.borrow(), vec!["abc".to_string()]);
    // 回答里的选中：点了输入框以后还画着吗（看墨色）
    let s = p.u.shot();
    let k = ink(false);
    let still = (0..200).any(|dx| s.at(r.x + 2.0 + dx as f32, r.y + 12.0) == k);
    p7(&format!("点了输入框以后，回答里还画着选中的墨色底：{still}"));
}

// ---------------- 7 到哪为止 ----------------

#[test]
#[ignore]
fn p_limits() {
    let mut p = P::open(SCALE, false, 1);
    let a = mixed(300, 0);
    let code = format!("{}\n{}", code_line(50), code_line(40));
    let b = format!("【下一条】{}", mixed(200, 5));
    // 一条回答：正文、代码块；下一条消息
    p.msgs.push(block(&a, false));
    p.msgs.push(block(&code, true));
    p.msgs.push(block(&b, false));
    p.frame();
    let r0 = p.msg_rect(0);
    let r1 = p.msg_rect(1);
    let r2 = p.msg_rect(2);
    // 从正文第一行中间拖到代码块里
    p.drag(r0.x + 100.0, r0.y + 12.0, r1.x + 100.0, r1.y + 10.0);
    let g1 = p.copy();
    p7(&format!(
        "正文拖进代码块：拿到 {} 个字，是正文里的一段：{}，带了代码：{}",
        g1.chars().count(),
        a.contains(&g1),
        g1.contains("let value")
    ));
    // 从正文拖到下一条消息
    p.drag(r0.x + 100.0, r0.y + 12.0, r2.x + 100.0, r2.y + 12.0);
    let g2 = p.copy();
    p7(&format!(
        "跨两条消息拖：拿到 {} 个字，是第一条里的一段：{}，带了第二条的字：{}",
        g2.chars().count(),
        a.contains(&g2),
        g2.contains("【下一条】")
    ));
    // ⌘A 只选这一块
    p.ctrl("a");
    let g3 = p.copy();
    p7(&format!("⌘A ⌘C：{} 个字，正好是正文这一块：{}", g3.chars().count(), g3 == a));
    // 「复制整条」：藏着的 SelectText 放整条，按钮调 copy-all
    let whole = format!("{a}\n```\n{code}\n```");
    p.inst().set_global_property("Bridge", "whole", Value::String(whole.as_str().into())).unwrap();
    p.u.pump();
    P::clear_clipboard();
    let btn = Ui::rect(&p.u.typed(0, "Button", false)[0]);
    p.u.click(btn.cx(), btn.cy());
    let g4 = P::clipboard().unwrap_or_default();
    p7(&format!(
        "点「复制整条」（藏着的那份 copy-all）：{} 个字，和整条一样：{}",
        g4.chars().count(),
        g4 == whole
    ));
    assert_eq!(g4, whole);
    assert!(a.contains(&g1) && a.contains(&g2) && !g1.contains("let value") && !g2.contains("【下一条】"));
}
