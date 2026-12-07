//! 第 2 步工序 5 的离屏检查：对话插件（`finyard.chat`）的界面、多行输入框、选择框。
//! `c_sample_*` 不起插件进程：把 `plugins/chat/` 的界面放进分区，直接设它的 `Bridge`（写死的样例数据），看样子、存图。
//! 别的检查起真的核心、真的对话插件和 Claude Code 插件（用假 claude），都标了 `ignore`，由 `scripts/chat.sh` 一项一项跑。
use std::path::PathBuf;

use serde_json::{Value as J, json};
use slint_interpreter::ComponentInstance;

use super::*;
use crate::{bridge, plugui};

fn chat_dir() -> PathBuf {
    repo().join("plugins/chat")
}

pub(super) fn evidence() -> PathBuf {
    let d = repo().join("evidence/step2-06");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 按 Bridge 的类型把 JSON 设进去。
fn set(inst: &ComponentInstance, b: &bridge::Bridge, name: &str, v: J) {
    let t = b.props.get(name).unwrap_or_else(|| panic!("Bridge 里没有 {name}"));
    let val = bridge::to_value(t, &v).unwrap_or_else(|e| panic!("{name}：{e}"));
    inst.set_global_property("Bridge", name, val).unwrap();
}

fn sess(conv: &str, status: i32, title: &str, sub: &str, hl: &str, since: &str, bars: &[i32]) -> J {
    json!({"group": false, "gtext": "", "gcount": "", "tone": 0, "conv": conv, "status": status, "title": title,
        "sub": sub, "hl": hl, "bars": bars, "since": since})
}

fn group(t: &str, n: usize, tone: i32) -> J {
    json!({"group": true, "gtext": t, "gcount": n.to_string(), "tone": tone, "conv": "", "status": 0, "title": "",
        "sub": "", "hl": "", "bars": [], "since": ""})
}

pub(super) fn line(kind: i32, n: i32, text: &str) -> J {
    json!({"kind": kind, "n": n, "text": text, "time": "", "blocks": [], "tools": [], "open": false, "card": 0,
        "opts": [], "writing": -1})
}

fn bars(seed: i32) -> Vec<i32> {
    (0..20).map(|i| (i * 7 + seed) % 4).collect()
}

/// 截图用的样例：一屏会话列表、一屏对话、一屏选文件夹。
fn sample(inst: &ComponentInstance, b: &bridge::Bridge, mode: i32) {
    set(inst, b, "mode", json!(mode));
    set(inst, b, "count", json!("6 个"));
    set(inst, b, "today", json!("今天花了 $4.12"));
    set(
        inst,
        b,
        "sessions",
        json!([
            group("等你", 2, 1),
            sess("a", 4, "订单导出加日期筛选", "Claude", "等你批准", "等了 40 秒", &bars(1)),
            sess("b", 4, "首页改版文案", "Claude", "等你回答", "等了 6 分钟", &bars(2)),
            group("在跑", 2, 0),
            sess("c", 0, "支付回调重试", "Claude · 在跑", "", "3 秒前", &bars(3)),
            sess("d", 0, "审查 #214 登录限流", "Claude · 后台有 1 个命令在跑", "", "11 秒前", &bars(0)),
            group("歇着", 2, 0),
            sess("e", 2, "周报草稿", "Claude · 歇着", "", "10:31", &[]),
            sess("f", 6, "接口文档更新", "Claude", "接不上", "09:58", &[]),
        ]),
    );
    set(inst, b, "folders", json!(["/Users/me/work/shop-api", "/Users/me/work/site", "/Users/me/notes"]));
    set(inst, b, "title", json!("订单导出加日期筛选"));
    set(inst, b, "meta", json!("Claude · 第 3 轮 · 已花 $0.42"));
    set(inst, b, "model", json!("默认"));
    set(inst, b, "bars", json!(bars(5)));
    let mut l0 = line(0, 1, "先看一下现在的导出接口是怎么查的");
    l0["time"] = json!("10:31");
    let mut l1 = line(1, 2, "");
    l1["blocks"] = json!([{"text": "现在是一次查出全部订单再写文件，没有任何筛选。10 万条订单时要 14 秒。", "mono": false},
        {"text": "let rows = db.query(\"select * from orders\")?;", "mono": true}]);
    let l2 = line(2, 3, "读了 2 个文件 · 12 秒");
    let l3 = line(6, 4, "这一轮 $0.04 · 18 秒");
    let mut l4 = line(0, 5, "跑一下测试");
    l4["time"] = json!("10:41");
    let mut l5 = line(1, 6, "");
    l5["blocks"] = json!([{"text": "要跑订单模块的测试，这条命令需要你批准。", "mono": false}]);
    let mut l6 = line(3, 7, "运行命令  cargo test -p orders\n在目录    ~/work/shop-api");
    l6["time"] = json!("等了 40 秒");
    let mut l7 = line(4, 8, "");
    l7["time"] = json!("等了 6 秒");
    l7["opts"] = json!([
        {"kind": 0, "q": 0, "i": 0, "label": "日期默认取多少天？", "desc": "", "picked": false},
        {"kind": 1, "q": 0, "i": 0, "label": "30 天", "desc": "和现在的报表一样", "picked": false},
        {"kind": 1, "q": 0, "i": 1, "label": "7 天", "desc": "", "picked": false},
        {"kind": 2, "q": 0, "i": 0, "label": "", "desc": "", "picked": false},
    ]);
    let l8 = line(5, 9, "换成了 claude-haiku-test");
    set(inst, b, "lines", json!([l0, l1, l2, l3, l4, l5, l6, l7, l8]));
    set(inst, b, "queued", json!([{"qid": "q1", "preview": "顺便把 README 里的接口说明也改了"}]));
    set(inst, b, "running", json!(true));
    set(inst, b, "can-send", json!(true));
}

fn open_sample(dark: bool) -> (Ui, ComponentInstance, bridge::Bridge) {
    let u = Ui::open(dark);
    // 左右切开：左边会话列表、右边对话，照截图的比例
    let ms = u
        .app(|a| a.load_ui(0, &chat_dir()))
        .unwrap_or_else(|e| panic!("对话插件的界面编不过：\n{}", e.join("\n")));
    eprintln!("编对话插件的界面 {ms:.1} ms");
    let c = plugui::compile("finyard.chat", &chat_dir(), "ui/main.slint").unwrap_or_else(|e| panic!("{}", e.join("\n")));
    let b = bridge::read(&c.def, "ui/main.slint").unwrap();
    u.shot();
    let inst = plugui::instance_of(0).expect("分区 0 里没有对话插件的界面");
    (u, inst, b)
}

/// 前一半的样子：写死的样例数据，三种 mode 各一张。深色另一项跑（同一个线程里开第二个窗口找不到插件界面）。
fn sample_shots(dark: bool) {
    {
        let (u, inst, b) = open_sample(dark);
        let m = if dark { "dark" } else { "light" };
        for (mode, name) in [(0, "sample-sessions"), (2, "sample-chat"), (1, "sample-folder")] {
            sample(&inst, &b, mode);
            let shot = u.shot();
            shot.save(&evidence().join(format!("{name}-{m}.png")));
            // 没有事的样子不算：这几张都有等你的卡片或行，只看彩色只有两种
            let p = shot.pixels();
            assert_eq!(p.third, 0, "{name}-{m} 有第三种彩色");
        }
    }
}

#[test]
fn c_sample_light() {
    sample_shots(false);
}

#[test]
fn c_sample_dark() {
    sample_shots(true);
}

fn ctrl(u: &Ui, k: &str) {
    use slint::platform::WindowEvent;
    let c: slint::SharedString = slint::platform::Key::Control.into();
    u.window.dispatch_event(WindowEvent::KeyPressed { text: c.clone() });
    u.key(k);
    u.window.dispatch_event(WindowEvent::KeyReleased { text: c });
    u.pump();
}

fn composer(u: &Ui, pane: u64) -> (Rect, String) {
    let v = u.typed(pane, "TextArea", false);
    assert_eq!(v.len(), 1, "分区 {pane} 里多行输入框有 {} 个", v.len());
    (Ui::rect(&v[0]), v[0].accessible_value().unwrap_or_default().to_string())
}

fn clip_put(s: &str) {
    CLIPBOARD.with(|b| b.borrow_mut()[0] = Some(s.to_string()));
}

/// 多行输入框：2 万字、2 倍缩放、半宽的分区，放光标、全选、滚很远不崩；超了不收，显示「太长了」。
/// 照任务 1 `p_long` 的做法：光标放在最上面再滚到最下面画一帧（光标离窗口最远），反过来再一次。
#[test]
fn c_textarea_long() {
    let (u, inst, b) = open_sample(false);
    sample(&inst, &b, 2);
    set(&inst, &b, "lines", json!([]));
    set(&inst, &b, "queued", json!([]));
    assert!(u.app(|a| a.split(0, true)));
    u.shot();
    let (r, _) = composer(&u, 0);
    eprintln!("输入框 {:.0}×{:.0}", r.w, r.h);
    // 2 万个字，汉字和字母混排，每 10 个字一个换行：2000 行，2 倍下 8 万个物理像素高，远过 32767
    let pat: Vec<char> = "这是需求 abc\n一段 English\n".chars().collect();
    let long: String = (0..20000).map(|i| pat[i % pat.len()]).collect();
    u.click(r.cx(), r.cy());
    clip_put(&long);
    ctrl(&u, "v");
    let t0 = std::time::Instant::now();
    u.shot();
    let (r2, got) = composer(&u, 0);
    assert_eq!(got.chars().count(), 20000, "贴进去的不是 2 万字");
    eprintln!("贴 2 万字、画一帧 {:.1} ms，框高 {:.0}（最多 8 行）", t0.elapsed().as_secs_f64() * 1e3, r2.h);
    assert!(r2.h <= 20.0 * 8.0 + 12.0 + 1.0, "框高 {} 超过 8 行", r2.h);
    // 再打一个字：不收，显示「太长了」
    u.key("多");
    u.shot();
    assert_eq!(composer(&u, 0).1.chars().count(), 20000, "超了还收了");
    assert!(!u.all("太长了，最多 20000 个字").is_empty(), "没显示「太长了」");
    // 全选，滚到最上、最下各画一帧（选中的底色在 2000 行上）
    let (r3, _) = composer(&u, 0);
    let scroll_to = |dy: f32| {
        for _ in 0..300 {
            u.scroll(r3.cx(), r3.cy(), dy);
        }
        u.shot()
    };
    ctrl(&u, "a");
    let top = scroll_to(400.0);
    let bottom = scroll_to(-400.0);
    // 真的滚了：框里的字上下两张不一样（第一行「这是需求」，最后一行「一段」）
    let crop = |s: &Shot| -> Vec<u8> {
        let mut v = vec![];
        for y in (r3.y as usize + 4)..(r3.y as usize + 30) {
            for x in (r3.x as usize + 8)..(r3.x as usize + 120) {
                v.extend_from_slice(&s.at(x as f32, y as f32));
            }
        }
        v
    };
    assert_ne!(crop(&top), crop(&bottom), "滚轮没滚动输入框");
    // 滚到最上面，在第一行点一下放下光标，再滚到最下面画一帧：光标离看得见的地方最远（p_long 崩的那种）
    scroll_to(400.0);
    u.click(r3.x + 20.0, r3.y + 14.0);
    u.shot();
    scroll_to(-400.0);
    // 光标放在最后，滚到最上面
    u.click(r3.x + 20.0, r3.y + r3.h - 14.0);
    ctrl(&u, slint::SharedString::from(slint::platform::Key::End).as_ref());
    scroll_to(400.0);
    // 删掉一个字以后又能打字了，「太长了」消失
    u.key(slint::platform::Key::Backspace);
    u.key("好");
    u.shot();
    assert_eq!(composer(&u, 0).1.chars().count(), 20000);
    assert!(u.all("太长了，最多 20000 个字").is_empty(), "收下以后「太长了」还在");
    eprintln!("RESULT 2 万字（2000 行）、2 倍、半宽：放光标、全选、滚很远都不崩");
}

/// 回车发送、Shift+回车换行；选过回答里的字以后直接打字，字进输入框；选字时按回车不发。
#[test]
fn c_focus_keys() {
    let (u, inst, b) = open_sample(false);
    sample(&inst, &b, 2);
    let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    inst.set_global_callback("Bridge", "send", {
        let s3 = sent.clone();
        move |a| {
            if let Some(slint_interpreter::Value::String(t)) = a.first() {
                s3.borrow_mut().push(t.to_string());
            }
            slint_interpreter::Value::Void
        }
    })
    .unwrap();
    u.shot();
    let (r, _) = composer(&u, 0);
    u.click(r.cx(), r.cy());
    u.typing("第一行");
    u.window.dispatch_event(slint::platform::WindowEvent::KeyPressed {
        text: slint::platform::Key::Shift.into(),
    });
    u.key(slint::platform::Key::Return);
    u.window.dispatch_event(slint::platform::WindowEvent::KeyReleased {
        text: slint::platform::Key::Shift.into(),
    });
    u.typing("第二行");
    assert_eq!(composer(&u, 0).1, "第一行\n第二行", "Shift+回车没换行");
    assert!(sent.borrow().is_empty(), "Shift+回车发出去了");
    u.key(slint::platform::Key::Return);
    assert_eq!(sent.borrow().as_slice(), ["第一行\n第二行"], "回车没发出去");
    assert_eq!(composer(&u, 0).1, "", "发出去以后输入框没清空");
    // 中文输入法：还有没上屏的拼音时按回车不发；上屏以后回车照常发
    ime(&u, "", "ni");
    u.key(slint::platform::Key::Return);
    assert_eq!(sent.borrow().len(), 1, "拼音没上屏时按回车发出去了");
    ime(&u, "你", "");
    assert_eq!(composer(&u, 0).1, "你", "上屏的字没进输入框");
    u.key(slint::platform::Key::Return);
    assert_eq!(sent.borrow().last().map(String::as_str), Some("你"), "上屏以后回车没发");
    // 在回答里拖着选一段，再按回车：不发
    let st = u.typed(0, "SelectText", false);
    let a = st.iter().map(Ui::rect).find(|x| x.w > 100.0 && x.h > 10.0).expect("没找到回答");
    u.press(a.x + 2.0, a.y + 10.0);
    u.move_to(a.x + 80.0, a.y + 10.0);
    u.release(a.x + 80.0, a.y + 10.0);
    u.key(slint::platform::Key::Return);
    assert_eq!(sent.borrow().len(), 2, "选字时按回车发出去了");
    // 接着打字：字进输入框，焦点回到输入框
    u.typing("接着说");
    assert_eq!(composer(&u, 0).1, "接着说", "选过字以后打的字没进输入框");
    u.key(slint::platform::Key::Return);
    assert_eq!(sent.borrow().last().map(String::as_str), Some("接着说"), "焦点没回到输入框");
    eprintln!("RESULT 回车发、Shift+回车换行、拼音没上屏时回车不发、选字时回车不发、选过字以后打字进输入框");
}

/// 第 2 步工序 6（p5 第 1 条）：带一串组合重音符的字，按字素簇算字数很少，字节却很多。
/// 1500 个「a + 100 个重音符」：按 Slint 的数法 1500 个字，却有 30 万字节。
/// 多行输入框、单行输入框都不收（保留原来的字，显示太长了），不然发出去整条回调超过 256 KiB 被主程序丢掉。
/// 审查里的例子（一个 a 后面 15 万个重音符）只在发行版里试：调试版里 Slint 用的排版库 parley 0.11.1 数一个字素簇里的字符用的是 8 位数，
/// 超过 255 个就溢出 panic（`shape/mod.rs:270`，在我们查长短之前排版）。发行版不查溢出。
#[test]
fn c_textarea_bytes() {
    let (u, inst, b) = open_sample(false);
    sample(&inst, &b, 2);
    u.shot();
    let one: String = std::iter::once('a').chain(std::iter::repeat_n('\u{0301}', 100)).collect();
    let combo = one.repeat(1500);
    assert_eq!(combo.len(), 301_500);
    let worst: String = std::iter::once('a').chain(std::iter::repeat_n('\u{0301}', 150_000)).collect();
    let (r, _) = composer(&u, 0);
    u.click(r.cx(), r.cy());
    u.typing("原来的字");
    clip_put(&combo);
    ctrl(&u, "v");
    u.shot();
    assert_eq!(composer(&u, 0).1, "原来的字", "30 万字节的一个字收进去了");
    assert!(!u.all("太长了，最多 20000 个字").is_empty(), "没显示太长了");
    if !cfg!(debug_assertions) {
        clip_put(&worst);
        ctrl(&u, "v");
        u.shot();
        assert_eq!(composer(&u, 0).1, "原来的字", "一个 a 加 15 万个重音符收进去了");
    }
    // 普通的长字照收：2 万个汉字（6 万字节）
    ctrl(&u, "a");
    clip_put(&"汉".repeat(20000));
    ctrl(&u, "v");
    u.shot();
    assert_eq!(composer(&u, 0).1.chars().count(), 20000, "2 万个汉字没收");
    // 改名的单行输入框：同一串也不收
    let t = u.rect_of("对话:标题");
    u.click(t.cx(), t.cy());
    u.shot();
    let f = u.find("对话:改名");
    assert_eq!(f.accessible_value().unwrap_or_default(), "订单导出加日期筛选");
    clip_put(&combo);
    ctrl(&u, "v");
    u.shot();
    assert_eq!(
        u.find("对话:改名").accessible_value().unwrap_or_default(),
        "订单导出加日期筛选",
        "单行输入框收了 30 万字节的一个字"
    );
    assert!(!u.all("太长了，这里放不下").is_empty(), "单行输入框没显示太长了");
    eprintln!("RESULT 30 万字节的一个字：多行、单行输入框都不收，原来的字还在；2 万个汉字照收");
}

/// 第 2 步工序 6 第 2 轮（q5 第 1 条）：插件把 `max-chars` 调到 6 万，粘贴 5 万个 U+0001（5 万字节，转成 JSON 30 万字节）：
/// 字数照样按不许放宽的 2 万算，不收。单行输入框也有 2 万个字的上限。
#[test]
fn c_textarea_char_cap() {
    let dir = std::env::temp_dir().join(format!("fy-charcap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("ui")).unwrap();
    std::fs::write(
        dir.join("ui/main.slint"),
        "import { TextArea, TextField } from \"@finyard\";\nexport global Bridge { }\n\
         export component Main inherits FocusScope {\n  VerticalLayout {\n    a := TextArea { max-chars: 60000; accessible-label: \"多行\"; }\n\
             TextField { accessible-label: \"单行\"; }\n  }\n}\n",
    )
    .unwrap();
    let u = Ui::open(false);
    u.app(|a| a.load_ui(0, &dir)).unwrap_or_else(|e| panic!("{}", e.join("\n")));
    u.shot();
    let ctl = "\u{1}".repeat(50_000);
    assert!(serde_json::to_string(&ctl).unwrap().len() > 256 * 1024);
    for name in ["TextArea", "TextField"] {
        let field = |u: &Ui| u.typed(0, name, false).into_iter().next().unwrap_or_else(|| panic!("没有 {name}"));
        let r = Ui::rect(&field(&u));
        u.click(r.cx(), r.cy());
        u.typing("原来的字");
        clip_put(&ctl);
        ctrl(&u, "v");
        u.shot();
        let v = field(&u).accessible_value().unwrap_or_default().to_string();
        assert_eq!(v, "原来的字", "{name}输入框收了 5 万个控制字符（{} 字节）", v.len());
    }
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!("RESULT max-chars 调到 6 万也按 2 万个字算；5 万个 U+0001 多行、单行都不收");
}

/// 第 2 步工序 6（p4 第 7 条）：发不出去的字还回来时，输入框里已经在写别的了：不盖掉，给一个「换回」，点了两句换过来，哪句都不丢。
/// 输入框空着时照旧直接放回去。
#[test]
fn c_draft_kept() {
    let (u, inst, b) = open_sample(false);
    sample(&inst, &b, 2);
    u.shot();
    let (r, _) = composer(&u, 0);
    u.click(r.cx(), r.cy());
    u.typing("新写的 B");
    // 插件那边排着两句没发出去的（这一项不起插件：插件该做的「拿走、排回去」由这里照着设）
    set(&inst, &b, "unsent", json!(["没发出去的 A", "没发出去的 A2"]));
    set(&inst, &b, "draft-seq", json!(1));
    u.shot();
    assert_eq!(composer(&u, 0).1, "新写的 B", "还回来的字盖掉了正在写的");
    assert!(!u.all("有 2 句没发出去，点了换回输入框").is_empty(), "没说有 2 句");
    let chip = u.rect_of("对话:换回没发出去的");
    u.click(chip.cx(), chip.cy());
    u.shot();
    assert_eq!(composer(&u, 0).1, "没发出去的 A", "点了没换回最早的那句");
    set(&inst, &b, "unsent", json!(["没发出去的 A2", "新写的 B"]));
    let chip = u.rect_of("对话:换回没发出去的");
    u.click(chip.cx(), chip.cy());
    u.shot();
    assert_eq!(composer(&u, 0).1, "没发出去的 A2", "再点一次没轮到下一句");
    // 都拿完了：「换回」不在
    set(&inst, &b, "unsent", json!([]));
    u.shot();
    assert!(u.all("对话:换回没发出去的").is_empty(), "没有没发出去的了，「换回」还在");
    // 输入框空着时还回来一句：直接放进去
    ctrl(&u, "a");
    u.key(slint::platform::Key::Backspace);
    set(&inst, &b, "unsent", json!(["又一句 C"]));
    set(&inst, &b, "draft-seq", json!(2));
    u.shot();
    assert_eq!(composer(&u, 0).1, "又一句 C", "输入框空着时没直接放回去");
    eprintln!("RESULT 还回来的字不盖掉正在写的；几句没发出去的一句一句换回来；空着时直接放回");
}

/// 第 2 步工序 6（p5 第 5 条）：光标在一段自动换行的长字最后，分区变窄以后字往下排，光标照样在看得见的地方。
#[test]
fn c_textarea_narrow() {
    let (u, inst, b) = open_sample(false);
    sample(&inst, &b, 2);
    set(&inst, &b, "lines", json!([]));
    u.shot();
    let (r, _) = composer(&u, 0);
    u.click(r.cx(), r.cy());
    // 一段不带换行的字：宽的时候 4 行左右，变窄以后超过 8 行，要滚
    u.typing(&"长句子".repeat(110));
    u.shot();
    let input_bottom = |u: &Ui| -> (f32, f32) {
        let ti = u
            .of_type("TextInput")
            .into_iter()
            .map(|e| Ui::rect(&e))
            .find(|x| x.h > 30.0)
            .expect("没找到多行输入框的 TextInput");
        let (frame, _) = composer(u, 0);
        eprintln!("输入框 {:.0}×{:.0}，TextInput {:.0}×{:.0} 在 y={:.0}", frame.w, frame.h, ti.w, ti.h, ti.y);
        (ti.y + ti.h, frame.y + frame.h)
    };
    let (ib, fb) = input_bottom(&u);
    eprintln!("宽的时候：字的下边 {ib:.0}，框的下边 {fb:.0}");
    assert!(u.app(|a| a.split(0, true)));
    u.shot();
    u.shot();
    let (ib, fb) = input_bottom(&u);
    eprintln!("变窄以后：字的下边 {ib:.0}，框的下边 {fb:.0}");
    // 光标在最后一行：字的下边要落在框里（滚到了最底下）
    assert!(ib <= fb + 0.5 && ib >= fb - 20.0, "变窄以后光标那一行不在框里：字的下边 {ib}，框的下边 {fb}");
    eprintln!("RESULT 分区变窄以后光标那一行还在框里");
}

/// 输入法的一步：`commit` 不空是上屏这些字，否则是正在拼 `preedit`（Slint 的组字事件，真窗口里 winit 发的就是这个）。
fn ime(u: &Ui, commit: &str, preedit: &str) {
    use i_slint_core::input::{InternalKeyEvent, KeyEventType};
    let mut e = InternalKeyEvent {
        event_type: if commit.is_empty() {
            KeyEventType::UpdateComposition
        } else {
            KeyEventType::CommitComposition
        },
        preedit_text: preedit.into(),
        ..Default::default()
    };
    e.key_event.text = commit.into();
    u.window
        .dispatch_event(slint::platform::WindowEvent::internal(i_slint_core::platform::InternalEvent::Key(e)));
    u.pump();
}

// ---------------- 起真的核心、真的插件（scripts/chat.sh 跑） ----------------

use super::wire_checks::{Rig, bin, note};
use finyard_core::plugins::Action;

pub(super) const CHAT: &str = "finyard.chat";
pub(super) const CLAUDE: &str = "finyard.claude";

/// 带内置插件的一次检查（可执行文件由 `Rig::builtin_dir` 照 `scripts/stage.sh` 摆）。
pub(super) fn crig(name: &str) -> Rig {
    let mut r = Rig::new(name);
    r.builtin = true;
    r.with_chat = true;
    r
}

pub(super) fn invoke(pane: u64, name: &str, args: &[slint_interpreter::Value]) {
    let inst = plugui::instance_of(pane).unwrap_or_else(|| panic!("分区 {pane} 里没有插件界面"));
    inst.invoke_global("Bridge", name, args).unwrap_or_else(|e| panic!("调 {name}：{e}"));
}

pub(super) fn sv(s: &str) -> slint_interpreter::Value {
    slint_interpreter::Value::String(s.into())
}

/// 对话插件放进分区 0，等它画出会话列表。
pub(super) fn chat_up(r: &mut Rig, pane: u64) {
    r.act(Action::Enable, CHAT);
    r.pick(pane, CHAT);
    r.until("对话插件在分区里显示出来", 8000, |r| {
        r.get(pane, "mode") == json!(0) && r.get(pane, "banner").is_string()
    });
}

pub(super) fn picks_open(r: &Rig) -> usize {
    r.app(|a| a.core.as_ref().map_or(0, |c| c.picks.len()))
}

/// 新对话选文件夹（假的选择框，R2）：选了换成一个空的对话；取消留在选文件夹；同一个视图第二个回 busy；
/// 关了视图回 view_closed；host.log 里记着谁问的、选了什么。
#[test]
#[ignore]
fn ch_pick() {
    let mut r = crig("ch-pick");
    r.open();
    // Claude 插件这一项不起（这里只看选择框）：停着，对话顶上写停着
    r.act(Action::Disable, CLAUDE);
    chat_up(&mut r, 0);
    invoke(0, "new-conv", &[]);
    r.until("换成选文件夹", 3000, |r| r.get(0, "mode") == json!(1));
    // 取消
    invoke(0, "other-folder", &[]);
    r.until("选择框开着", 3000, |r| picks_open(r) == 1);
    assert!(r.app(|a| a.pick_answer(0, None)));
    r.spin(300);
    assert_eq!(r.get(0, "mode"), json!(1), "取消以后不该离开选文件夹");
    // 同一个视图同时两个：第二个回 busy（插件日志里有）
    invoke(0, "other-folder", &[]);
    invoke(0, "other-folder", &[]);
    r.until("对话插件收到 busy", 3000, |r| r.plugin_log(CHAT).contains("选择框没弹：busy"));
    assert_eq!(picks_open(&r), 1);
    // 选了一个文件夹
    let dir = r.home.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.to_string_lossy().to_string();
    assert!(r.app(|a| a.pick_answer(0, Some(path.clone()))));
    r.until("换成空的对话", 3000, |r| r.get(0, "mode") == json!(2));
    assert!(r.get(0, "meta").as_str().unwrap().contains(&path), "对话标题下没写文件夹：{}", r.get(0, "meta"));
    assert_eq!(r.get(0, "lines"), json!([]));
    // 插件这一代结束（被杀）时框开着：不回答，也撤掉（R2 照 C8）
    invoke(0, "back", &[]);
    invoke(0, "new-conv", &[]);
    invoke(0, "other-folder", &[]);
    r.until("选择框开着", 3000, |r| picks_open(r) == 1);
    let g = r.generation(CHAT);
    r.signal(CHAT, "-KILL");
    r.until("这一代结束，框撤掉", 5000, |r| {
        picks_open(r) == 0 && r.host_log().contains("这一代结束了，撤框，不回答") && r.host_log().contains("撤框：关掉了（假的框）")
    });
    let killed = r.host_log().matches("撤框：关掉了（假的框）").count();
    // 新一代画过会话列表才算（横幅是插件设的，没设过是空的）
    r.until("对话插件起来了", 20_000, |r| r.generation(CHAT) > g && r.ready_presented(0).0);
    r.spin(300);
    // 视图关了：回 view_closed
    invoke(0, "back", &[]);
    invoke(0, "new-conv", &[]);
    invoke(0, "other-folder", &[]);
    r.until("选择框又开着", 3000, |r| picks_open(r) == 1);
    r.app(|a| a.close(0));
    r.until("对话插件收到 view_closed", 3000, |r| {
        picks_open(r) == 0 && r.host_log().contains("视图关了，撤框，回 view_closed")
    });
    // 撤框（C8）：视图关了，开着的框要关掉，不只是删记录
    r.until("视图关了，框撤掉", 3000, |r| {
        r.host_log().matches("撤框：关掉了（假的框）").count() > killed
    });
    let log = r.host_log();
    for want in ["选择框 finyard.chat", "结论：取消", "回 busy", &format!("结论：选了「{path}」")] {
        assert!(log.contains(want), "host.log 里没有「{want}」");
    }
    note("RESULT 假选择框：选了、取消、busy、view_closed 都对，视图关了、这一代结束了都撤框，host.log 记着");
    r.finish();
}

// ---------------- 后一半：接上真的 Claude Code 插件（假 claude） ----------------

/// 让 Claude 插件起假 claude（Q9）：`FINYARD_CLAUDE_BIN`、`FINYARD_CLAUDE_ARGS` 核心照常传给插件。
/// 假 claude 的日志写在这次的临时目录里，命令行带着标记，查残留时找得到。
/// `SHELL` 换成 `/bin/sh`：插件起来时问登录 shell 要 `PATH`，用户的 zsh 起得慢，和这里要量的无关。
pub(super) fn fake(r: &Rig, extra: &[&str]) {
    let mut a = vec!["--fake-log".to_string(), r.home.join("fake.log").display().to_string()];
    a.extend(extra.iter().map(|s| s.to_string()));
    // SAFETY: 检查一项一个进程、一个线程（--test-threads=1），设的时候没有别的线程在读环境变量。
    unsafe {
        std::env::set_var("FINYARD_CLAUDE_BIN", bin("fake-claude"));
        std::env::set_var("FINYARD_CLAUDE_ARGS", json!(a).to_string());
        std::env::set_var("SHELL", "/bin/sh");
    }
}

/// 起核心、对话插件放进分区 0，等 Claude 插件 `up`（顶上那一行没了）。
pub(super) fn crig_up(name: &str, extra: &[&str]) -> Rig {
    let mut r = crig(name);
    fake(&r, extra);
    r.open();
    chat_up(&mut r, 0);
    claude_up(&mut r);
    r
}

/// 等对话插件收到 Claude 插件 `up`（P4 的 `peer`）。不能只看横幅是不是空的：横幅这个属性没设过时默认就是空字符串。
pub(super) fn claude_up(r: &mut Rig) {
    r.until("对话插件收到 Claude 插件 up", 15_000, |r| {
        r.host_log().contains("告诉 finyard.chat")
            && r.host_log()
                .lines()
                .rev()
                .find(|l| l.contains("peer：告诉 finyard.chat"))
                .is_some_and(|l| l.ends_with("现在是 up"))
    });
    r.until("对话顶上没有横幅", 3000, |r| r.get(0, "banner") == json!(""));
}

pub(super) fn lines(r: &Rig, pane: u64) -> Vec<J> {
    r.get(pane, "lines").as_array().cloned().unwrap_or_default()
}

/// 一行里给人看的字：`text` 加上回答的每一块。
pub(super) fn line_text(l: &J) -> String {
    let mut s = l["text"].as_str().unwrap_or("").to_string();
    for b in l["blocks"].as_array().map(Vec::as_slice).unwrap_or_default() {
        s += b["text"].as_str().unwrap_or("");
    }
    s
}

pub(super) fn has_line(r: &Rig, pane: u64, kind: i64, want: &str) -> bool {
    lines(r, pane).iter().any(|l| l["kind"] == json!(kind) && line_text(l).contains(want))
}

/// 一轮完了的行（kind 6）有几行。
pub(super) fn turn_ends(r: &Rig, pane: u64) -> usize {
    lines(r, pane).iter().filter(|l| l["kind"] == json!(6)).count()
}

/// Q9：发第一句之前（这里是第一个 claude 起来时）看插件日志里那一行，用的是假 claude。
pub(super) fn launched_fake(r: &mut Rig) {
    r.until("插件日志里有「启动 claude」那一行", 15_000, |r| {
        r.plugin_log(CLAUDE).contains("启动 claude：")
    });
    let log = r.plugin_log(CLAUDE);
    let line = log.lines().find(|l| l.contains("启动 claude：")).unwrap();
    assert!(line.contains("fake-claude") && line.contains(&r.tag), "起的不是这次的假 claude：{line}");
}

/// 在分区里开一个新对话：新对话 → 选最近的文件夹（没有就直接给一个）→ 发第一句，等这一轮完了。
pub(super) fn new_conv(r: &mut Rig, pane: u64, first: &str) {
    invoke(pane, "new-conv", &[]);
    r.until("换成选文件夹", 3000, |r| r.get(pane, "mode") == json!(1));
    let dir = r.home.join("work");
    std::fs::create_dir_all(&dir).unwrap();
    invoke(pane, "folder", &[sv(&dir.to_string_lossy())]);
    r.until("换成空的对话", 3000, |r| r.get(pane, "mode") == json!(2));
    invoke(pane, "send", &[sv(first)]);
    let before = turn_ends(r, pane);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    r.until_doing(
        "第一轮做完",
        25_000,
        |_| {},
        |r| {
            if std::time::Instant::now() > end {
                // 没等到：先把两个插件的日志、这一块现在的行打出来再失败（失败后临时目录就删了）
                for id in [CHAT, CLAUDE] {
                    note(&format!("LOG {id}:\n{}", r.plugin_log(id)));
                }
                note(&format!("FAKE:\n{}", std::fs::read_to_string(r.home.join("fake.log")).unwrap_or_default()));
                note(&format!(
                    "LINES {:?} mode={} banner={}",
                    lines(r, pane),
                    r.get(pane, "mode"),
                    r.get(pane, "banner")
                ));
                note(&format!("HOST:\n{}", r.host_log()));
                // 对话插件卡在哪：用系统的 sample 看一眼它的调用栈（只看自己起的、核对过标记的进程）
                let pid = r.pid(CHAT);
                let out = std::process::Command::new("/usr/bin/sample").args([&pid.to_string(), "1"]).output();
                note(&format!(
                    "SAMPLE:\n{}",
                    out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
                ));
                panic!("20 秒没等到第一轮做完");
            }
            turn_ends(r, pane) > before
        },
    );
}

/// 在对话里发一句，等这一轮完了。
pub(super) fn say(r: &mut Rig, pane: u64, text: &str) {
    let before = turn_ends(r, pane);
    invoke(pane, "send", &[sv(text)]);
    r.until(&format!("「{text}」这一轮做完"), 20_000, |r| turn_ends(r, pane) > before);
}

/// 接通：新对话、选文件夹、发一句、出字、一轮完了；标题取第一句、回到会话列表能看到它。
#[test]
#[ignore]
fn ch_basic() {
    let mut r = crig_up("ch-basic", &[]);
    new_conv(&mut r, 0, "你好，先看一下现在的导出接口");
    launched_fake(&mut r);
    assert!(has_line(&r, 0, 0, "你好，先看一下现在的导出接口"), "你的话不在对话里：{:?}", lines(&r, 0));
    assert!(has_line(&r, 0, 1, "echo: 你好"), "回答不在对话里：{:?}", lines(&r, 0));
    r.until("标题取第一句的前 20 个字", 3000, |r| {
        r.get(0, "title") == json!("你好，先看一下现在的导出接口")
    });
    r.until("标题下写第 1 轮", 3000, |r| r.get(0, "meta").as_str().unwrap_or("").contains("第 1 轮"));
    say(&mut r, 0, "fake:text 300");
    invoke(0, "back", &[]);
    r.until("会话列表里有这个对话", 3000, |r| {
        r.get(0, "mode") == json!(0)
            && r.get(0, "sessions")
                .as_array()
                .is_some_and(|s| s.iter().any(|x| x["title"] == json!("你好，先看一下现在的导出接口")))
    });
    note("RESULT 新对话、发一句、出字、一轮完了、标题、会话列表都对");
    r.finish();
}

/// 一行的条目号。
fn ln(l: &J) -> i64 {
    l["n"].as_i64().unwrap_or(0)
}

/// 最后一行某种 kind 的。
fn last_of(r: &Rig, pane: u64, kind: i64) -> Option<J> {
    lines(r, pane).into_iter().rev().find(|l| l["kind"] == json!(kind))
}

/// 发一句，不等这一轮完。
fn say_nowait(pane: u64, text: &str) {
    invoke(pane, "send", &[sv(text)]);
}

/// 批准卡片：批准、拒绝各一次，答过以后卡片换成一行字；要权限到卡片画出来的时间。
#[test]
#[ignore]
fn ch_permit() {
    let mut r = crig_up("ch-permit", &[]);
    new_conv(&mut r, 0, "hi");
    for (allow, want, card) in [(true, "permit:allow", "批准了"), (false, "permit:deny", "拒绝了")] {
        let before = turn_ends(&r, 0);
        say_nowait(0, "fake:permit");
        let t = r.until("批准卡片画出来", 5000, |r| last_of(r, 0, 3).is_some_and(|l| l["card"] == json!(0)));
        let card_line = last_of(&r, 0, 3).unwrap();
        assert!(line_text(&card_line).contains("echo hi"), "卡片上没有命令：{card_line}");
        note(&format!("发出到卡片画出 {:.0} ms（含假 claude 起工具）", t.as_secs_f64() * 1e3));
        invoke(
            0,
            "permit",
            &[slint_interpreter::Value::Number(ln(&card_line) as f64), slint_interpreter::Value::Bool(allow)],
        );
        r.until("这一轮做完", 10_000, |r| turn_ends(r, 0) > before);
        assert!(has_line(&r, 0, 1, want), "回答里没有 {want}：{:?}", lines(&r, 0));
        r.until("卡片换成一行字", 3000, |r| {
            last_of(r, 0, 3).is_some_and(|l| l["card"] == json!(1) && line_text(&l).contains(card))
        });
    }
    note("RESULT 批准、拒绝都对，答过的卡片换成一行字");
    r.finish();
}

/// 选择题：两道题（第二道多选）点选项再点「好了」；一道题点「自己写」写字。按序号、按字答（Q2）。
#[test]
#[ignore]
fn ch_choice() {
    use slint_interpreter::Value::Number as N;
    let mut r = crig_up("ch-choice", &[]);
    new_conv(&mut r, 0, "hi");
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:ask 2");
    r.until("选择题卡片画出来", 5000, |r| last_of(r, 0, 4).is_some_and(|l| l["card"] == json!(0)));
    let c = last_of(&r, 0, 4).unwrap();
    let opts = c["opts"].as_array().unwrap();
    // 两道题各：题目、3 个选项、自己写；最后一个「好了」
    assert_eq!(opts.len(), 2 * 5 + 1, "卡片上的东西不对：{c}");
    assert_eq!(opts.last().unwrap()["kind"], json!(3), "多选、几道题时要有「好了」");
    let k = N(ln(&c) as f64);
    invoke(0, "pick-opt", &[k.clone(), N(0.0), N(1.0)]);
    invoke(0, "pick-opt", &[k.clone(), N(1.0), N(0.0)]);
    invoke(0, "pick-opt", &[k.clone(), N(1.0), N(2.0)]);
    r.until("点过的选项标上", 3000, |r| {
        last_of(r, 0, 4).is_some_and(|l| l["opts"].as_array().unwrap().iter().filter(|o| o["picked"] == json!(true)).count() == 3)
    });
    invoke(0, "choice-done", &[k]);
    r.until("这一轮做完", 10_000, |r| turn_ends(r, 0) > before);
    assert!(
        has_line(&r, 0, 1, "opt01") && has_line(&r, 0, 1, "opt10, opt12"),
        "答得不对：{:?}",
        lines(&r, 0)
    );
    r.until("卡片换成一行字", 3000, |r| last_of(r, 0, 4).is_some_and(|l| l["card"] == json!(1)));
    // 一道单选题：点「自己写」，写好回车就交
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:ask 1");
    r.until("又一张选择题卡片", 5000, |r| last_of(r, 0, 4).is_some_and(|l| l["card"] == json!(0)));
    let c = last_of(&r, 0, 4).unwrap();
    assert!(c["opts"].as_array().unwrap().iter().all(|o| o["kind"] != json!(3)), "一道单选题不该有「好了」");
    let k = N(ln(&c) as f64);
    invoke(0, "write-opt", &[k.clone(), N(0.0)]);
    r.until("出一个输入框", 3000, |r| last_of(r, 0, 4).is_some_and(|l| l["writing"] == json!(0)));
    invoke(0, "write-done", &[k, N(0.0), sv("自己写的十五天")]);
    r.until("这一轮做完", 10_000, |r| turn_ends(r, 0) > before);
    assert!(has_line(&r, 0, 1, "自己写的十五天"), "自己写的没答过去：{:?}", lines(&r, 0));
    note("RESULT 选择题：单选、多选、「好了」、自己写都答对了");
    r.finish();
}

/// 「自己写」的输入框里真的打字：鼠标点进去，敲一半，等 2.5 秒（卡片上的「等了 N 秒」走了字），再敲一半，回车交。
/// 真窗口里走出来的：卡片这一行每秒换一次，行里嵌的选项列表跟着换成一张内容一样的新表，输入框被重造，打的字和焦点都丢。
#[test]
#[ignore]
fn ch_choice_typed() {
    use slint_interpreter::Value::Number as N;
    let mut r = crig_up("ch-choice-typed", &[]);
    new_conv(&mut r, 0, "hi");
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:ask 1");
    r.until("选择题卡片画出来", 5000, |r| last_of(r, 0, 4).is_some_and(|l| l["card"] == json!(0)));
    let c = last_of(&r, 0, 4).unwrap();
    invoke(0, "write-opt", &[N(ln(&c) as f64), N(0.0)]);
    r.until("出一个输入框", 3000, |r| !r.ui().all("对话:自己写").is_empty());
    let f = r.ui().rect_of("对话:自己写");
    r.ui().click(f.cx(), f.cy());
    r.ui().typing("先打一半");
    let t0 = last_of(&r, 0, 4).unwrap()["time"].clone();
    r.spin(2500);
    assert_ne!(last_of(&r, 0, 4).unwrap()["time"], t0, "「等了 N 秒」没走字，这一项没验到");
    r.ui().typing("再打一半");
    r.ui().key(slint::platform::Key::Return);
    r.until("这一轮做完", 10_000, |r| turn_ends(r, 0) > before);
    assert!(has_line(&r, 0, 1, "先打一半再打一半"), "自己写的没答过去：{:?}", lines(&r, 0));
    note("RESULT 自己写：敲到一半过了 2.5 秒，字和焦点都在，回车交上去了");
    r.finish();
}

/// 排队、撤回：在跑时发两句，输入框上方「排着 2 条」；撤回一条，这一轮完了只发出去另一条。
#[test]
#[ignore]
fn ch_queue() {
    let mut r = crig_up("ch-queue", &[]);
    new_conv(&mut r, 0, "hi");
    say_nowait(0, "fake:sleep 4000");
    r.until("在跑（有「打断」）", 5000, |r| r.get(0, "running") == json!(true));
    say_nowait(0, "甲排队");
    say_nowait(0, "乙排队");
    r.until("排着 2 条", 5000, |r| r.get(0, "queued").as_array().is_some_and(|q| q.len() == 2));
    assert!(!has_line(&r, 0, 0, "甲排队"), "排着的不该当成你的话");
    let q = r.get(0, "queued");
    let first = q[0]["qid"].as_str().unwrap().to_string();
    assert_eq!(q[0]["preview"], json!("甲排队"));
    invoke(0, "unqueue", &[sv(&first)]);
    r.until("撤回以后排着 1 条", 5000, |r| {
        r.get(0, "queued").as_array().is_some_and(|q| q.len() == 1)
    });
    r.until("这一轮完了，排着的那条发出去、做完", 20_000, |r| {
        has_line(r, 0, 1, "echo: 乙排队") && r.get(0, "queued").as_array().is_some_and(Vec::is_empty)
    });
    assert!(!has_line(&r, 0, 0, "甲排队"), "撤回的那条发出去了");
    note("RESULT 排着 2 条、撤回 1 条、另一条这一轮完了自动发出");
    r.finish();
}

/// 换模型：点模型名展开卡片（不是 PopupWindow），点一个，标题下的模型名跟着换。
#[test]
#[ignore]
fn ch_model() {
    let mut r = crig_up("ch-model", &[]);
    new_conv(&mut r, 0, "hi");
    invoke(0, "show-models", &[]);
    r.until("模型卡片展开", 3000, |r| r.get(0, "models-open") == json!(true));
    let models = r.get(0, "models");
    assert_eq!(models.as_array().map_or(0, Vec::len), 2, "能换的模型：{models}");
    r.spin(100);
    assert!(!r.ui().all("模型:Haiku").is_empty(), "卡片上没画出 Haiku");
    invoke(0, "set-model", &[sv("claude-haiku-test")]);
    r.until("卡片收起", 3000, |r| r.get(0, "models-open") == json!(false));
    say(&mut r, 0, "再说一句");
    r.until("标题下的模型名换了", 5000, |r| {
        r.get(0, "model") == json!("claude-haiku-test")
    });
    note("RESULT 换模型：卡片展开、点了换、标题下跟着换");
    r.finish();
}

/// 改名：标题和会话列表都换成新名字。
#[test]
#[ignore]
fn ch_rename() {
    let mut r = crig_up("ch-rename", &[]);
    new_conv(&mut r, 0, "原来的名字");
    invoke(0, "rename", &[sv("  新名字  ")]);
    r.until("标题换了", 5000, |r| r.get(0, "title") == json!("新名字"));
    invoke(0, "back", &[]);
    r.until("会话列表里也换了", 5000, |r| {
        r.get(0, "sessions").as_array().is_some_and(|s| s.iter().any(|x| x["title"] == json!("新名字")))
    });
    note("RESULT 改名：标题、会话列表都换了");
    r.finish();
}

/// 复制整条：一轮里几段回答全文进离屏剪贴板；全文不在每一行的数据里。
#[test]
#[ignore]
fn ch_copy() {
    let mut r = crig_up("ch-copy", &[]);
    new_conv(&mut r, 0, "hi");
    say(&mut r, 0, "fake:twoblocks");
    let end = last_of(&r, 0, 6).unwrap();
    let want: String = lines(&r, 0)
        .iter()
        .filter(|l| l["kind"] == json!(1) && ln(l) > ln(&lines(&r, 0).iter().rev().find(|x| x["kind"] == json!(0)).unwrap().clone()))
        .map(line_text)
        .collect();
    assert!(lines(&r, 0).iter().all(|l| l.get("copy").is_none()), "行里不该带全文");
    clip_put("");
    invoke(0, "copy", &[slint_interpreter::Value::Number(ln(&end) as f64)]);
    r.until("剪贴板里是这一轮的全文", 3000, |_| {
        CLIPBOARD.with(|b| b.borrow()[0].clone()).is_some_and(|s| !s.is_empty())
    });
    let got = CLIPBOARD.with(|b| b.borrow()[0].clone()).unwrap();
    assert_eq!(got.replace('\n', ""), want.replace('\n', ""), "复制的不是这一轮全部回答");
    note(&format!("RESULT 复制整条：{} 个字进了离屏剪贴板", got.chars().count()));
    r.finish();
}

/// 打断：在跑时点「打断」，2 秒内停下（这一轮记「打断了」），之后能接着聊。
#[test]
#[ignore]
fn ch_interrupt() {
    let mut r = crig_up("ch-interrupt", &[]);
    new_conv(&mut r, 0, "hi");
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:sleep 60000");
    r.until("在跑（有「打断」）", 5000, |r| r.get(0, "running") == json!(true));
    r.spin(300);
    invoke(0, "stop", &[]);
    let t = r.until("停下", 2000, |r| turn_ends(r, 0) > before && r.get(0, "running") == json!(false));
    assert!(last_of(&r, 0, 6).is_some_and(|l| line_text(&l).contains("打断了")), "这一轮没记「打断了」");
    note(&format!("RESULT 点打断到停下 {:.0} ms", t.as_secs_f64() * 1e3));
    say(&mut r, 0, "接着聊");
    assert!(has_line(&r, 0, 1, "echo: 接着聊"));
    note("RESULT 打断以后接着聊照常");
    r.finish();
}

/// 一个分区画出来的像素（比较两张图里同一个分区用）。
fn pane_px(r: &Rig, s: &Shot, pane: u64) -> Vec<u8> {
    let p = r.ui().pane_rect(pane);
    let mut v = vec![];
    for y in (p.y as usize + 60)..(p.y + p.h) as usize - 70 {
        for x in (p.x as usize + 4)..(p.x + p.w) as usize - 4 {
            // Rig 的窗口按 r.scale 画，不是 Shot::at 认的 SCALE
            v.extend_from_slice(&s.px((x as f32 * r.scale) as usize, (y as f32 * r.scale) as usize));
        }
    }
    v
}

/// 两个分区开着同一个对话、第三个是会话列表；返回 (对话 A 在的两块, 会话列表那块)。
/// 会话列表里点一行，在最近用过的那个对话视图里打开：所以先让分区 1 开另一个对话，再从分区 2 点 A，A 就开到分区 1。
fn two_panes(r: &mut Rig) -> (u64, u64, u64) {
    new_conv(r, 0, "对话甲");
    let p1 = r.split(0, true);
    r.pick(p1, CHAT);
    r.until("分区 1 是会话列表", 5000, |r| r.get(p1, "mode") == json!(0));
    new_conv(r, p1, "对话乙");
    let p2 = r.split(p1, false);
    r.pick(p2, CHAT);
    r.until("分区 2 的会话列表里有对话甲", 5000, |r| {
        r.get(p2, "sessions")
            .as_array()
            .is_some_and(|s| s.iter().any(|x| x["title"] == json!("对话甲")))
    });
    let conv = r
        .get(p2, "sessions")
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["title"] == json!("对话甲"))
        .unwrap()["conv"]
        .as_str()
        .unwrap()
        .to_string();
    invoke(p2, "open", &[sv(&conv)]);
    r.until("对话甲开到分区 1（最近用过的对话视图）", 5000, |r| {
        r.get(p1, "title") == json!("对话甲")
    });
    assert_eq!(r.get(p2, "mode"), json!(0), "点的那块不该换");
    (0, p1, p2)
}

/// 同一个对话开在两个分区：插件只订阅一次，两份同步显示，各自滚动。
#[test]
#[ignore]
fn ch_two_panes() {
    let mut r = crig_up("ch-two", &[]);
    let (a, b, _) = two_panes(&mut r);
    r.until("两份一样", 5000, |r| lines(r, a) == lines(r, b));
    for i in 0..6 {
        say(&mut r, a, &format!("fake:text {}", 200 + i));
    }
    r.until("在 a 里发的，b 里同样出来", 5000, |r| {
        lines(r, a) == lines(r, b) && turn_ends(r, b) >= 7
    });
    // 只订了一次
    // 只订了一次：对话甲、对话乙各一次，甲开到第二块时没有再订
    let subs = r
        .host_log()
        .lines()
        .filter(|l| l.contains("finyard.chat → finyard.claude agent/conv sub"))
        .count();
    assert_eq!(subs, 2, "对话插件订 conv 的次数不对（甲、乙各一次）");
    // 各自滚动：b 往上滚，a 不动
    r.spin(200);
    let s0 = r.ui().shot();
    let pb = r.ui().pane_rect(b);
    for _ in 0..20 {
        r.ui().scroll(pb.x + pb.w / 2.0, pb.y + pb.h / 2.0, 200.0);
    }
    r.spin(200);
    let s1 = r.ui().shot();
    assert_ne!(pane_px(&r, &s0, b), pane_px(&r, &s1, b), "b 没滚动");
    assert_eq!(pane_px(&r, &s0, a), pane_px(&r, &s1, a), "滚 b 时 a 也动了");
    note("RESULT 同一个对话开在两块：两份同步，各自滚动");
    r.finish();
}

/// Claude 插件被杀：对话顶上显示「在重启」，回来以后自动接上，条目不重复、不漏，接着能聊。
#[test]
#[ignore]
fn ch_killed() {
    let mut r = crig_up("ch-killed", &[]);
    new_conv(&mut r, 0, "hi");
    for i in 0..3 {
        say(&mut r, 0, &format!("第 {i} 句"));
    }
    let before = lines(&r, 0);
    let g = r.generation(CLAUDE);
    r.signal(CLAUDE, "-KILL");
    r.until("对话顶上显示「在重启」", 5000, |r| {
        r.get(0, "banner") == json!("Claude Code 插件在重启")
    });
    r.until("Claude 插件回来了，横幅没了", 20_000, |r| {
        r.generation(CLAUDE) > g && r.get(0, "banner") == json!("")
    });
    r.until("条目重新拿回来", 5000, |r| lines(r, 0).len() >= before.len());
    let after = lines(&r, 0);
    let ns = |v: &[J]| v.iter().map(ln).collect::<Vec<_>>();
    assert_eq!(ns(&after), ns(&before), "接上以后的行和被杀前不一样");
    // 收尾过（Q1）的条目会多一条 note，这里一轮都完了，不该有
    assert_eq!(
        after.iter().map(line_text).collect::<Vec<_>>(),
        before.iter().map(line_text).collect::<Vec<_>>()
    );
    say(&mut r, 0, "回来以后");
    let after2 = lines(&r, 0);
    let mut seen = std::collections::BTreeSet::new();
    for l in &after2 {
        assert!(ln(l) <= 0 || seen.insert(ln(l)), "条目 {} 重复了", ln(l));
    }
    assert!(has_line(&r, 0, 1, "echo: 回来以后"));
    note("RESULT Claude 插件被杀：显示在重启，回来后自动接上，条目不重复不漏，接着能聊");
    r.finish();
}

/// 截图（真插件、假 claude）：左边会话列表、右边对话。一张是工具行 + 等你批准 + 排着的，一张是选择题，一张是新对话选文件夹。
/// 两倍缩放，存进 evidence/step2-06/，不算金样（图里有钟点）。只许出现两种彩色（E9）。
fn real_shots(dark: bool) {
    let m = if dark { "dark" } else { "light" };
    let mut r = crig(&format!("ch-shots-{m}"));
    r.scale = 2.0;
    fake(&r, &[]);
    r.open();
    if dark {
        r.app(|a| a.core.as_ref().unwrap().plugs.set_theme("finyard.dark"));
    }
    // 左边（分区 0）会话列表，右边对话
    chat_up(&mut r, 0);
    claude_up(&mut r);
    let c = r.split(0, true);
    r.pick(c, CHAT);
    r.until("右边是会话列表", 5000, |r| r.get(c, "mode") == json!(0));
    new_conv(&mut r, c, "订单导出加日期筛选");
    say(&mut r, c, "fake:text 120");
    // 等你批准，再排一句
    say_nowait(c, "fake:permit");
    r.until("批准卡片", 5000, |r| last_of(r, c, 3).is_some_and(|l| l["card"] == json!(0)));
    say_nowait(c, "顺便把 README 里的接口说明也改了");
    r.until("排着 1 条", 5000, |r| r.get(c, "queued").as_array().is_some_and(|q| q.len() == 1));
    invoke(c, "tools", &[slint_interpreter::Value::Number(ln(&last_of(&r, c, 2).unwrap()) as f64)]);
    r.until("工具行点开", 3000, |r| last_of(r, c, 2).is_some_and(|l| l["open"] == json!(true)));
    let check = |r: &mut Rig, name: &str| {
        // 跟着最新：截的时候右边对话的最后一行（卡片）整个在屏上
        r.until(&format!("{name}-{m} 最后一行在屏上"), 200, |r| tail_seen(r, c));
        r.dump(&evidence(), &format!("{name}-{m}"));
        let p = r.ui().shot().pixels();
        assert_eq!(p.third, 0, "{name}-{m} 有第三种彩色");
    };
    check(&mut r, "chat-permit");
    let card = last_of(&r, c, 3).unwrap();
    let before = turn_ends(&r, c);
    invoke(
        c,
        "permit",
        &[slint_interpreter::Value::Number(ln(&card) as f64), slint_interpreter::Value::Bool(true)],
    );
    r.until("批准后这一轮和排着的那句都做完", 15_000, |r| turn_ends(r, c) >= before + 2);
    say_nowait(c, "fake:ask 2");
    r.until("选择题卡片", 5000, |r| last_of(r, c, 4).is_some_and(|l| l["card"] == json!(0)));
    check(&mut r, "chat-choice");
    invoke(0, "new-conv", &[]);
    r.until("左边换成选文件夹", 3000, |r| {
        r.get(0, "mode") == json!(1) && r.get(0, "folders").as_array().is_some_and(|f| !f.is_empty())
    });
    check(&mut r, "chat-folder");
    note(&format!("RESULT 截图（{m}）：chat-permit、chat-choice、chat-folder，只有两种彩色"));
    r.finish();
}

#[test]
#[ignore]
fn ch_shots_light() {
    real_shots(false);
}

#[test]
#[ignore]
fn ch_shots_dark() {
    real_shots(true);
}

/// 对话列表看得见的范围、最后一行（条目号最大的那一行里最靠下的）的位置。最后一行不在界面里（滚远了没造出来）给 None。
fn tail_pos(r: &Rig, pane: u64) -> (Rect, Option<Rect>) {
    let inst = r.ui().inst(pane);
    let list = Ui::rect(&r.ui().in_inst(pane, "对话:列表"));
    let want = lines(r, pane).last().map(|l| l["n"].to_string()).unwrap_or_default();
    let row = i_slint_backend_testing::ElementHandle::find_by_accessible_label(&inst, "对话:行")
        .filter(|e| r.ui().in_pane(pane, e, true) && e.accessible_value().is_some_and(|v| v.as_str() == want))
        .map(|e| Ui::rect(&e))
        .max_by(|a, b| a.y.total_cmp(&b.y));
    (list, row)
}

/// 最后一行整个落在对话列表看得见的范围里。
fn tail_seen(r: &Rig, pane: u64) -> bool {
    match tail_pos(r, pane) {
        (l, Some(t)) => t.y >= l.y - 0.5 && t.y + t.h <= l.y + l.h + 0.5,
        _ => false,
    }
}

/// 转到 `done` 成立再多转 300 毫秒，一直看：`panes` 里每一块的最后一行不在屏上的时间不许超过 200 毫秒。返回最长的那一次（毫秒）。
fn watch_tail(r: &mut Rig, panes: &[u64], what: &str, ms: u64, mut done: impl FnMut(&mut Rig) -> bool) -> f64 {
    let t0 = std::time::Instant::now();
    let mut off: Vec<Option<std::time::Instant>> = vec![None; panes.len()];
    let mut worst = 0f64;
    let mut end: Option<std::time::Instant> = None;
    r.resume();
    loop {
        r.round();
        let now = std::time::Instant::now();
        for (i, &p) in panes.iter().enumerate() {
            if tail_seen(r, p) {
                off[i] = None;
            } else {
                let since = *off[i].get_or_insert(now);
                let gone = (now - since).as_secs_f64() * 1e3;
                worst = worst.max(gone);
                assert!(gone <= 200.0, "{what}：分区 {p} 的最后一行 {gone:.0} ms 不在屏上：{:?}", tail_pos(r, p));
            }
        }
        if end.is_none() && done(r) {
            end = Some(now + std::time::Duration::from_millis(300));
        }
        if end.is_some_and(|e| now > e) {
            return worst;
        }
        assert!(t0.elapsed() < std::time::Duration::from_millis(ms), "{what}：{ms} ms 内没等到");
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
}

/// 列表里整个在屏上的行：(条目号, 竖着的位置)。
fn rows_in_view(r: &Rig, pane: u64) -> Vec<(String, f32)> {
    let inst = r.ui().inst(pane);
    let l = Ui::rect(&r.ui().in_inst(pane, "对话:列表"));
    let mut v: Vec<_> = i_slint_backend_testing::ElementHandle::find_by_accessible_label(&inst, "对话:行")
        .filter(|e| r.ui().in_pane(pane, e, true))
        .map(|e| (e.accessible_value().unwrap_or_default().to_string(), Ui::rect(&e)))
        .filter(|(_, t)| t.y >= l.y && t.y + t.h <= l.y + l.h)
        .map(|(n, t)| (n, t.y))
        .collect();
    v.sort_by(|a, b| a.1.total_cmp(&b.1));
    v.dedup();
    v
}

/// 跟着最新（R3）：停在最底下时，出字、批准卡片、选择题卡片、一下子长很多的一段进来，200 毫秒内最后一行整个在屏上；
/// 两块开着同一个对话，两块都跟着；人往上滚过以后新的进来这一屏不动；点「有新消息，回到最新」以后又跟着。
#[test]
#[ignore]
fn ch_follow() {
    use slint_interpreter::Value::{Bool as B, Number as N};
    let mut r = crig_up("ch-follow", &[]);
    new_conv(&mut r, 0, "hi");
    // 先放满一屏多
    for i in 0..4 {
        say(&mut r, 0, &format!("fake:text {}", 200 + i));
    }
    let mut worst = vec![];
    // 出字
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:text 400");
    worst.push(("出字", watch_tail(&mut r, &[0], "出字", 20_000, |r| turn_ends(r, 0) > before)));
    // 批准卡片，批了以后接着出字
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:permit");
    worst.push((
        "批准卡片",
        watch_tail(&mut r, &[0], "批准卡片", 5000, |r| last_of(r, 0, 3).is_some_and(|l| l["card"] == json!(0))),
    ));
    invoke(0, "permit", &[N(ln(&last_of(&r, 0, 3).unwrap()) as f64), B(true)]);
    worst.push(("批了以后", watch_tail(&mut r, &[0], "批了以后", 10_000, |r| turn_ends(r, 0) > before)));
    // 选择题卡片，答了以后接着出字
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:ask 1");
    worst.push((
        "选择题卡片",
        watch_tail(&mut r, &[0], "选择题卡片", 5000, |r| {
            last_of(r, 0, 4).is_some_and(|l| l["card"] == json!(0))
        }),
    ));
    let k = ln(&last_of(&r, 0, 4).unwrap()) as f64;
    invoke(0, "pick-opt", &[N(k), N(0.0), N(1.0)]);
    worst.push(("答了以后", watch_tail(&mut r, &[0], "答了以后", 10_000, |r| turn_ends(r, 0) > before)));
    // 一下子长很多：本地命令的回答一整段一次来（不是一点点出的）
    let long = "长".repeat(1200);
    say_nowait(0, &format!("fake:local {long}"));
    worst.push((
        "一下子长很多",
        watch_tail(&mut r, &[0], "一下子长很多", 10_000, |r| {
            lines(r, 0).iter().any(|x| x["kind"] != json!(0) && line_text(x).contains(&long))
        }),
    ));
    let h = tail_pos(&r, 0).1.unwrap().h;
    assert!(h > 300.0, "长的那一段只有 {h} 高，不算一下子长很多");
    // 人往上滚过：新的进来，这一屏不动
    let l = Ui::rect(&r.ui().in_inst(0, "对话:列表"));
    for _ in 0..5 {
        r.ui().scroll(l.cx(), l.cy(), 200.0);
    }
    r.spin(600);
    assert!(!tail_seen(&r, 0), "往上滚了，最后一行还在屏上");
    let seen = rows_in_view(&r, 0);
    assert!(!seen.is_empty());
    say(&mut r, 0, "fake:text 300");
    r.spin(300);
    assert_eq!(rows_in_view(&r, 0), seen, "往上滚过以后，新的进来这一屏动了");
    // 滚回最底下：又跟着
    for _ in 0..40 {
        r.ui().scroll(l.cx(), l.cy(), -400.0);
    }
    r.spin(600);
    assert!(tail_seen(&r, 0), "滚回最底下，最后一行不在屏上");
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:text 400");
    worst.push((
        "滚回最底下以后",
        watch_tail(&mut r, &[0], "滚回最底下以后", 20_000, |r| turn_ends(r, 0) > before),
    ));
    // 两块开着同一个对话：两块都跟着
    let (a, b, _) = two_panes(&mut r);
    for i in 0..3 {
        say(&mut r, a, &format!("fake:text {}", 200 + i));
    }
    let before = turn_ends(&r, a);
    say_nowait(a, "fake:text 400");
    worst.push(("两块", watch_tail(&mut r, &[a, b], "两块", 20_000, |r| turn_ends(r, b) > before)));
    let before = turn_ends(&r, a);
    say_nowait(a, "fake:permit");
    worst.push((
        "两块批准卡片",
        watch_tail(&mut r, &[a, b], "两块批准卡片", 5000, |r| {
            last_of(r, b, 3).is_some_and(|l| l["card"] == json!(0))
        }),
    ));
    invoke(a, "permit", &[N(ln(&last_of(&r, a, 3).unwrap()) as f64), B(true)]);
    worst.push((
        "两块批了以后",
        watch_tail(&mut r, &[a, b], "两块批了以后", 10_000, |r| turn_ends(r, b) > before),
    ));
    note(&format!("RESULT 跟着最新，最后一行不在屏上最长（目标 ≤ 200 ms）：{worst:?}"));
    note("RESULT 往上滚过以后新的进来这一屏不动；滚回最底下又跟着");
    r.finish();
}

/// 点「有新消息，回到最新」以后又跟着：500 条的对话往前翻一页（这一屏不到最新），出一轮，点那个按钮。
#[test]
#[ignore]
fn ch_follow_newest() {
    let mut r = crig("ch-follow-newest");
    fake(&r, &[]);
    ledger(&r, "big", "五百条的对话", 500);
    r.open();
    chat_up(&mut r, 0);
    claude_up(&mut r);
    open_conv(&mut r, 0, "big", 500);
    r.spin(300);
    // 放到最底下以后不再自己改来改去：歇着的这半秒里不该一直重画
    let f = r.frames;
    r.spin(500);
    let idle = r.frames - f;
    assert!(tail_seen(&r, 0), "点开以后最后一行不在屏上");
    invoke(0, "load-older", &[]);
    r.until("往前翻了一页", 5000, |r| lines(r, 0).first().map(ln).unwrap_or(500) < 300);
    let before = lines(&r, 0).len();
    say_nowait(0, "fake:text 300");
    r.until("有新消息", 20_000, |r| r.get(0, "newer") == json!(true));
    r.spin(300);
    assert_eq!(lines(&r, 0).len(), before, "往前翻时这一屏不该接新的");
    let chip = Ui::rect(&r.ui().in_inst(0, "对话:回到最新"));
    r.ui().click(chip.cx(), chip.cy());
    let w1 = watch_tail(&mut r, &[0], "点了回到最新", 5000, |r| r.get(0, "newer") == json!(false));
    say(&mut r, 0, "fake:text 50");
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:text 400");
    let w2 = watch_tail(&mut r, &[0], "回到最新以后出字", 20_000, |r| turn_ends(r, 0) > before);
    note(&format!("RESULT 点开 500 条以后歇着的半秒里画了 {idle} 帧"));
    assert!(idle <= 2, "放到最底下以后还在一直重画：半秒 {idle} 帧");
    note(&format!(
        "RESULT 点「有新消息，回到最新」以后又跟着：最后一行不在屏上最长 {w1:.0} ms、{w2:.0} ms（目标 ≤ 200）"
    ));
    r.finish();
}

// ---------------- 量时间、500 条、内存 ----------------

/// 底噪：另开一个线程，每 4 毫秒醒一次。记两样：
/// - 两次醒之间超过 50 毫秒的时段（从哪到哪）。说明这个进程那段时间排不上（机器太忙）。
/// - 每次醒来做一小段固定的计算（空机器上零点几毫秒），记下什么时候做的、用了多久。机器忙时进程没被挤掉、只是变慢
///   （排到慢的核上、和别人抢），第一样看不出来，这一样看得出：比这一次跑下来最快的那次慢了几倍。
///
/// 作废规则只有一份（`verdict`）：没到目标的每一段，只有跟底噪慢的时段重叠的才能作废，别的时段的底噪不算（q5 第 2 条）。
/// 每个 `Rig` 都带一个（界面线程两轮之间的检查都走它），scripts/chat-latency.sh 的几项也用它。
pub(super) struct Noise {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 测试钩子：底噪线程下一次醒来先多睡这么多毫秒（造一段「机器忙」）
    stall: std::sync::Arc<std::sync::atomic::AtomicU64>,
    rep: std::sync::Arc<std::sync::Mutex<NoiseReport>>,
    h: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub(super) struct NoiseReport {
    /// 两次醒之间最长多久（毫秒）
    pub(super) gap: f64,
    /// 两次醒之间超过 50 毫秒的时段
    slow: Vec<(std::time::Instant, std::time::Instant)>,
    /// 固定计算：（开始的时刻，用时）
    work: Vec<(std::time::Instant, std::time::Duration)>,
}

/// 固定的一段计算：不让编译器省掉。
fn fixed_work() -> u64 {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..150_000u64 {
        x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(i)).rotate_left(7);
    }
    x
}

impl Noise {
    pub(super) fn start() -> Noise {
        use std::sync::atomic::Ordering::Relaxed;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stall = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let rep = std::sync::Arc::new(std::sync::Mutex::new(NoiseReport::default()));
        let (s2, st2, r2) = (stop.clone(), stall.clone(), rep.clone());
        let h = std::thread::spawn(move || {
            let mut last = std::time::Instant::now();
            while !s2.load(Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(4 + st2.swap(0, Relaxed)));
                let now = std::time::Instant::now();
                std::hint::black_box(fixed_work());
                let took = now.elapsed();
                let mut r = r2.lock().unwrap();
                let g = (now - last).as_secs_f64() * 1e3;
                r.gap = r.gap.max(g);
                if g > 50.0 {
                    r.slow.push((last, now));
                }
                r.work.push((now, took));
                drop(r);
                last = std::time::Instant::now();
            }
        });
        Noise { stop, stall, rep, h: Some(h) }
    }

    /// 到现在为止记下的（不停）。
    pub(super) fn report(&self) -> NoiseReport {
        self.rep.lock().unwrap().clone()
    }

    /// 测试钩子：让底噪线程下一次多睡 `ms` 毫秒。
    pub(super) fn stall(&self, ms: u64) {
        self.stall.store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn halt(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.h.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Noise {
    fn drop(&mut self) {
        self.halt();
    }
}

impl NoiseReport {
    /// 固定计算这一次跑下来最快的那次（毫秒），基准。
    pub(super) fn base(&self) -> f64 {
        self.work.iter().map(|w| w.1.as_secs_f64() * 1e3).fold(f64::INFINITY, f64::min)
    }

    /// `from..to` 这段时间（各往外放 20 毫秒）里固定计算最慢的那次是基准的几倍。这段时间里一次都没做成，按很慢算。
    pub(super) fn slowdown(&self, from: std::time::Instant, to: std::time::Instant) -> f64 {
        let pad = std::time::Duration::from_millis(20);
        let (a, b) = (from.checked_sub(pad).unwrap_or(from), to + pad);
        let worst = self
            .work
            .iter()
            .filter(|w| w.0 >= a && w.0 <= b)
            .map(|w| w.1.as_secs_f64() * 1e3)
            .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        worst.map_or(f64::INFINITY, |w| w / self.base())
    }

    /// `from..to` 这段时间机器忙不忙：底噪两次醒之间超过 50 毫秒的时段跟它重叠，或者前后各 20 毫秒里固定计算慢到基准的 3 倍以上。
    /// 忙就返回原因。只看这一段，别的时段的底噪不算。
    pub(super) fn busy(&self, from: std::time::Instant, to: std::time::Instant) -> Option<String> {
        if let Some((a, b)) = self.slow.iter().find(|(a, b)| *a < to && *b > from) {
            return Some(format!("同一段时间底噪两次醒之间 {:.1} ms", (*b - *a).as_secs_f64() * 1e3));
        }
        let k = self.slowdown(from, to);
        (k >= 3.0).then(|| format!("同一段时间固定计算慢了 {k:.1} 倍（基准 {:.2} ms）", self.base()))
    }
}

/// 判一项量时间的检查（q5 第 2、3 条）。`overs` 是没到目标的每一段（从哪到哪、说明）：
/// 一段都没有是过；有跟底噪慢的时段都不重叠的就是不过（别的时段底噪再慢也不算）；全都跟底噪慢的时段重叠才作废、重跑。
#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    Pass,
    Void(String),
    Fail(String),
}

pub(super) fn verdict(overs: &[(std::time::Instant, std::time::Instant, String)], nz: &NoiseReport) -> Verdict {
    if overs.is_empty() {
        return Verdict::Pass;
    }
    let mut why = vec![];
    for (a, b, what) in overs {
        match nz.busy(*a, *b) {
            Some(w) => why.push(format!("{what}：{w}")),
            None => return Verdict::Fail(format!("{what}，那段时间底噪正常")),
        }
    }
    Verdict::Void(why.join("；"))
}

/// 一个样本：从哪到哪、多少毫秒。
pub(super) type Sample = (std::time::Instant, std::time::Instant, f64);

/// 没到目标的样本里，跟底噪慢的时段重叠的换成 0（不算），返回换过的。按换过的再判一次还不过，就是真不过。
fn discount(v: &[Sample], over: f64, nz: &NoiseReport) -> Vec<f64> {
    v.iter().map(|s| if s.2 > over && nz.busy(s.0, s.1).is_some() { 0.0 } else { s.2 }).collect()
}

fn ms_of(v: &[Sample]) -> Vec<f64> {
    v.iter().map(|s| s.2).collect()
}

/// 收尾：照原样判没到目标的（`raw`）；有没到的，把跟底噪慢的时段重叠的那些样本去掉再判（`kept`），这样都到了才作废（打 VOID）。
fn judge(nz: &NoiseReport, raw: &[String], kept: &[String]) {
    if raw.is_empty() {
        note(&format!("RESULT PASS 底噪 {:.1} ms", nz.gap));
        return;
    }
    if kept.is_empty() {
        note(&format!("RESULT VOID 没到目标的 {raw:?} 都跟底噪慢的时段重叠，这一次作废"));
        return;
    }
    panic!("没到目标：{raw:?}；去掉跟底噪慢的时段重叠的以后还是没到：{kept:?}");
}

/// 一组时间的「中位、最长」。
fn stats(v: &mut [f64]) -> (f64, f64) {
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[v.len() - 1])
}

/// 转一轮，返回这一轮画没画。
fn round_drawn(r: &mut Rig) -> bool {
    let f = r.frames;
    r.round();
    r.frames > f
}

/// 量三样（不用 nice，scripts/chat-latency.sh 跑）：
/// - 回车到你的话画出来（20 次）；
/// - 假 claude 写出一段字到画出来（`fake:tick`，每 33 毫秒一段，连着 10 秒；目标 p99 ≤ 50、最长 ≤ 70）；
/// - 发「要权限」那句的回车到卡片画出来（10 次；含假 claude 起工具、发请求，比「要权限到卡片」多算了一段）。
#[test]
#[ignore]
fn ch_latency() {
    let trace_file = std::env::temp_dir().join(format!("fyw-chat-trace-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&trace_file);
    // SAFETY: 一个线程，设的时候没有别的线程在读环境变量。
    unsafe { std::env::set_var("FINYARD_CHAT_TRACE", &trace_file) };
    let mut r = crig_up("ch-latency", &[]);
    new_conv(&mut r, 0, "hi");
    let (cr, _) = composer(r.ui(), 0);
    r.ui().click(cr.cx(), cr.cy());
    // 回车到你的话
    let mut enter = vec![];
    for i in 0..20 {
        let text = format!("量回车{i}");
        r.ui().typing(&text);
        let before = turn_ends(&r, 0);
        r.resume();
        let t0 = std::time::Instant::now();
        r.ui().key(slint::platform::Key::Return);
        loop {
            if round_drawn(&mut r) && has_line(&r, 0, 0, &text) {
                break;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(5), "5 秒没画出你的话");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        enter.push((t0, std::time::Instant::now(), t0.elapsed().as_secs_f64() * 1e3));
        r.until("这一轮做完", 10_000, |r| turn_ends(r, 0) > before);
    }
    let (m, w) = stats(&mut ms_of(&enter));
    note(&format!("RESULT 回车到你的话画出来：20 次，中位 {m:.1} ms、最长 {w:.1} ms（目标 ≤ 50）"));
    // 出字
    let before = turn_ends(&r, 0);
    // 分段：把「应用到界面」的时刻（Instant）换成单调钟
    let (mono0, inst0) = (finyard_core::procinfo::mono_ms(), std::time::Instant::now());
    let applied_from = r.applied.borrow().len();
    say_nowait(0, "fake:tick 300 33");
    let mut drawn_at: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut lat = vec![];
    let t0 = std::time::Instant::now();
    while turn_ends(&r, 0) == before {
        if round_drawn(&mut r) {
            let now = finyard_core::procinfo::mono_ms();
            if let Some(l) = last_of(&r, 0, 1) {
                for part in line_text(&l).split(';') {
                    if let Some(x) = part.strip_prefix('@').and_then(|x| x.parse::<f64>().ok())
                        && seen.insert(part.to_string())
                    {
                        drawn_at.insert(part.to_string(), now);
                        let at = std::time::Instant::now();
                        let d = std::time::Duration::from_secs_f64((now - x).max(0.0) / 1e3);
                        lat.push((at.checked_sub(d).unwrap_or(at), at, now - x));
                    }
                }
            }
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(40), "40 秒没出完");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let n = lat.len();
    let over: Vec<String> = lat.iter().filter(|x| x.2 > 50.0).map(|x| format!("{:.0}", x.2)).collect();
    let mut lv = ms_of(&lat);
    let (m, w) = stats(&mut lv);
    let p99 = lv[(n - 1) * 99 / 100];
    note(&format!(
        "RESULT 假 claude 写出一段字到画出来：{n} 段，中位 {m:.1} ms、p99 {p99:.1} ms、最长 {w:.1} ms（目标 p99 ≤ 50、最长 ≤ 70）；超过 50 的 {} 段 {over:?}；界面线程画得最慢的一帧见 SLOW_ROUND",
        over.len()
    ));
    assert!(n >= 290, "量到的段太少：{n}");
    segments(&trace_file, &r.applied.borrow()[applied_from..], mono0, inst0, &drawn_at);
    let _ = std::fs::remove_file(&trace_file);
    // 要权限到卡片
    let mut card = vec![];
    for _ in 0..10 {
        r.ui().typing("fake:permit");
        let before = turn_ends(&r, 0);
        let waiting = |r: &Rig| lines(r, 0).iter().filter(|l| l["kind"] == json!(3) && l["card"] == json!(0)).count();
        r.resume();
        let t0 = std::time::Instant::now();
        r.ui().key(slint::platform::Key::Return);
        loop {
            if round_drawn(&mut r) && waiting(&r) == 1 {
                break;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(5), "5 秒没画出卡片");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        card.push((t0, std::time::Instant::now(), t0.elapsed().as_secs_f64() * 1e3));
        let c = last_of(&r, 0, 3).unwrap();
        invoke(
            0,
            "permit",
            &[slint_interpreter::Value::Number(ln(&c) as f64), slint_interpreter::Value::Bool(true)],
        );
        r.until("这一轮做完", 10_000, |r| turn_ends(r, 0) > before);
        let (cr, _) = composer(r.ui(), 0);
        r.ui().click(cr.cx(), cr.cy());
    }
    let (m, w) = stats(&mut ms_of(&card));
    note(&format!("RESULT 回车发出到批准卡片画出来：10 次，中位 {m:.1} ms、最长 {w:.1} ms（目标 ≤ 200）"));
    // 三样目标：先照原样判，没到的再把跟底噪慢的时段重叠的样本去掉判一次（judge）
    let goals = |enter: Vec<f64>, mut lat: Vec<f64>, card: Vec<f64>| {
        let mut f = vec![];
        let ew = enter.iter().copied().fold(0.0, f64::max);
        if ew > 50.0 {
            f.push(format!("回车 {ew:.1} ms"));
        }
        lat.sort_by(f64::total_cmp);
        let (p99, lw) = (lat[(lat.len() - 1) * 99 / 100], lat[lat.len() - 1]);
        if p99 > 50.0 || lw > 70.0 {
            f.push(format!("出字 p99 {p99:.1} ms、最长 {lw:.1} ms"));
        }
        let cw = card.iter().copied().fold(0.0, f64::max);
        if cw > 200.0 {
            f.push(format!("卡片 {cw:.1} ms"));
        }
        f
    };
    let nz = r.noise.report();
    let raw = goals(ms_of(&enter), ms_of(&lat), ms_of(&card));
    let kept = goals(discount(&enter, 50.0, &nz), discount(&lat, 50.0, &nz), discount(&card, 200.0, &nz));
    r.finish();
    judge(&nz, &raw, &kept);
}

/// 在 Claude 插件的数据目录里造一个 `items` 个条目的对话（底账，Q1）：你的话、一段回答（约 300 个字）、一轮完了，轮着来。
fn ledger(r: &Rig, conv: &str, title: &str, items: u64) {
    let d = r.home.join("data/finyard.claude/convs");
    std::fs::create_dir_all(&d).unwrap();
    let dir = r.home.join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let t0 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64 - items * 1000;
    let mut s = json!({"meta": {"session": format!("00000000-0000-4000-8000-{:012}", conv.len()), "cwd": dir, "title": title}}).to_string() + "\n";
    let para = "这一段是造出来的回答，用来量五百条的对话。".repeat(14);
    for n in 1..=items {
        let at = t0 + n * 1000;
        let it = match n % 3 {
            1 => json!({"n": n, "rev": n, "kind": "user", "at_ms": at, "text": format!("第 {n} 句话")}),
            2 => json!({"n": n, "rev": n, "kind": "text", "at_ms": at, "text": format!("{n}：{para}"), "open": false}),
            _ => {
                json!({"n": n, "rev": n, "kind": "turn_end", "at_ms": at, "result": "ok", "turn_usd": 0.01, "total_usd": 0.01 * (n / 3) as f64, "ms": 3000, "local": false})
            }
        };
        s += &(json!({"item": it}).to_string() + "\n");
    }
    std::fs::write(d.join(format!("{conv}.jsonl")), s).unwrap();
}

/// 会话列表里点开一个对话，等最后一个条目画出来，返回用了多久。
fn open_conv(r: &mut Rig, pane: u64, conv: &str, last: u64) -> std::time::Duration {
    r.until("会话列表里有这个对话", 10_000, |r| {
        r.get(pane, "sessions").as_array().is_some_and(|s| s.iter().any(|x| x["conv"] == json!(conv)))
    });
    r.resume();
    let t0 = std::time::Instant::now();
    invoke(pane, "open", &[sv(conv)]);
    loop {
        if round_drawn(r) && lines(r, pane).iter().any(|l| ln(l) == last as i64) {
            return t0.elapsed();
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "10 秒没画出最后一屏");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// 往前翻到头：这一屏放下全部条目。
fn load_all(r: &mut Rig, pane: u64) {
    for _ in 0..10 {
        if r.get(pane, "older") != json!(true) {
            return;
        }
        let first = lines(r, pane).first().map(ln).unwrap_or(0);
        invoke(pane, "load-older", &[]);
        r.until("往前翻了一页", 5000, |r| {
            lines(r, pane).first().map(ln).unwrap_or(0) < first || r.get(pane, "older") != json!(true)
        });
    }
}

/// 重开以后之前的消息：Claude 插件起来时底账里已经有一个 500 条的对话，点开它 1 秒内画出最后一屏。
/// 之后往前翻到全部 500 条，一边出字（fake:tick）一边上下滚：界面线程两轮之间最长不超过 50 毫秒（C10 的量法）。
#[test]
#[ignore]
fn ch_big() {
    let mut r = crig("ch-big");
    fake(&r, &[]);
    ledger(&r, "big", "五百条的对话", 500);
    r.open();
    chat_up(&mut r, 0);
    claude_up(&mut r);
    let t0 = std::time::Instant::now();
    let t = open_conv(&mut r, 0, "big", 500);
    let open = (t0, std::time::Instant::now(), t.as_secs_f64() * 1e3);
    note(&format!(
        "RESULT 点开 500 条的对话到最后一屏画出来 {:.1} ms（目标 ≤ 1000）",
        t.as_secs_f64() * 1e3
    ));
    load_all(&mut r, 0);
    let n = lines(&r, 0).len();
    note(&format!("往前翻到头：这一屏 {n} 行"));
    assert!(lines(&r, 0).first().map(ln) == Some(1), "没翻到第 1 条");
    // 回到跟着最新：手里已经有全部 500 条，这一屏从第 1 条放到最新，新出的字接在后面
    invoke(0, "newest", &[]);
    r.until("回到跟着最新，500 条都在这一屏", 5000, |r| {
        r.get(0, "newer") == json!(false) && lines(r, 0).first().map(ln) == Some(1)
    });
    // 边出字边滚：2 万个字，每 10 个一段，段间 2 毫秒，切成几个条目（每个 16 KiB）
    let before = turn_ends(&r, 0);
    say_nowait(0, "fake:text 20000");
    let (cr, _) = composer(r.ui(), 0);
    let (x, y) = (cr.cx(), cr.y - 200.0);
    r.reset_gap();
    r.resume();
    let mut i = 0u32;
    let t0 = std::time::Instant::now();
    while turn_ends(&r, 0) == before || i < 100 {
        r.round();
        // 滚动是界面线程自己的活，算进两轮之间
        r.ui().scroll(x, y, if (i / 40).is_multiple_of(2) { 120.0 } else { -120.0 });
        i += 1;
        let c0 = std::time::Instant::now();
        let done = turn_ends(&r, 0) > before;
        r.last += c0.elapsed();
        if done && i >= 100 {
            break;
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(40), "40 秒没出完");
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    note(&format!(
        "RESULT 500 条边出字边滚：{i} 轮，界面线程两轮之间最长 {:.1} ms（目标 ≤ 50）",
        r.gap.as_secs_f64() * 1e3
    ));
    // 两样目标：重开 ≤ 1000 ms；边出字边滚每一个超过 50 ms 的间隔（Rig 记着从哪到哪）
    let nz = r.noise.report();
    let goals = |open: f64, overs: usize| {
        let mut f = vec![];
        if open > 1000.0 {
            f.push(format!("重开 {open:.1} ms"));
        }
        if overs > 0 {
            f.push(format!("边出字边滚有 {overs} 个间隔超过 50 ms（最长 {:?}）", r.gap));
        }
        f
    };
    let overs = r.overs();
    let raw = goals(open.2, overs.len());
    let kept = goals(discount(&[open], 1000.0, &nz)[0], overs.iter().filter(|o| nz.busy(o.0, o.1).is_none()).count());
    r.finish();
    judge(&nz, &raw, &kept);
}

/// 内存：主程序开着 3 个对话（各 500 条，都翻到头放进这一屏）、对话插件自己，各量一次 `phys_footprint`（活动监视器的「内存」那一列）。
/// 主程序这里是检查程序本身（多了测试框架，只会更大）。
/// 会话列表里点一行是开到最近用过的那个对话视图里，所以这样摆：分区 0 开 m1；分区 1 先开一个空的新对话，
/// 再从分区 3（会话列表）点 m2，开到分区 1；分区 2 同样，点 m3 开到分区 2。
#[test]
#[ignore]
fn ch_memory() {
    let mut r = crig("ch-memory");
    fake(&r, &[]);
    for c in ["m1", "m2", "m3"] {
        ledger(&r, c, &format!("五百条 {c}"), 500);
    }
    r.open();
    chat_up(&mut r, 0);
    claude_up(&mut r);
    let me = std::process::id() as i32;
    let fp = |pid: i32| finyard_core::procinfo::footprint(pid).unwrap_or(0) as f64 / 1048576.0;
    let main0 = fp(me);
    let chat0 = fp(r.pid(CHAT));
    let p1 = r.split(0, true);
    let p2 = r.split(p1, true);
    let pl = r.split(0, false);
    for p in [p1, p2, pl] {
        r.pick(p, CHAT);
        r.until("这一块是会话列表", 5000, |r| r.get(p, "mode") == json!(0));
    }
    open_conv(&mut r, 0, "m1", 500);
    for (p, c) in [(p1, "m2"), (p2, "m3")] {
        invoke(p, "new-conv", &[]);
        invoke(p, "folder", &[sv("/tmp")]);
        r.until("这一块是空的对话", 5000, |r| r.get(p, "mode") == json!(2));
        invoke(pl, "open", &[sv(c)]);
        r.until("开到这一块", 5000, |r| lines(r, p).iter().any(|l| ln(l) == 500));
    }
    for p in [0, p1, p2] {
        load_all(&mut r, p);
        assert_eq!(lines(&r, p).first().map(ln), Some(1), "分区 {p} 没翻到头");
    }
    let titles: Vec<J> = [0, p1, p2].iter().map(|p| r.get(*p, "title")).collect();
    assert_eq!(titles, vec![json!("五百条 m1"), json!("五百条 m2"), json!("五百条 m3")]);
    r.spin(1000);
    let (main1, chat1, claude1) = (fp(me), fp(r.pid(CHAT)), fp(r.pid(CLAUDE)));
    note(&format!(
        "RESULT 内存（phys_footprint）：主程序（检查程序）起来时 {main0:.1} MB，开着 3 个 500 条的对话 {main1:.1} MB（目标 ≤ 150）；\
         对话插件起来时 {chat0:.1} MB，之后 {chat1:.1} MB（目标 ≤ 20）；Claude 插件 {claude1:.1} MB"
    ));
    assert!(main1 <= 150.0, "主程序 {main1:.1} MB");
    assert!(chat1 <= 20.0, "对话插件 {chat1:.1} MB");
    r.finish();
}

/// 出字分段：每段字（`@<写出时刻>;`）在每一站的时刻。
/// 写出（假 claude）→ 对话插件收到 delta（RX）→ 对话插件发完界面消息（TX）→ 主程序应用到界面（APPLY）→ 这一帧画完（DRAWN）。
/// 写出 → RX 含 Claude 插件（33 毫秒合并）和核心转发；TX → APPLY 含核心、主程序 10 毫秒一轮的取消息。
fn segments(
    trace: &std::path::Path,
    applied: &[super::wire_checks::Applied],
    mono0: f64,
    inst0: std::time::Instant,
    drawn: &std::collections::BTreeMap<String, f64>,
) {
    let parts = |t: &str| -> Vec<String> { t.split(';').filter(|p| p.starts_with('@')).map(String::from).collect() };
    let mut rx: std::collections::BTreeMap<String, f64> = Default::default();
    let mut tx: std::collections::BTreeMap<String, f64> = Default::default();
    let mut pending: Vec<String> = vec![];
    for l in std::fs::read_to_string(trace).unwrap_or_default().lines() {
        let (t, what) = l.split_once(' ').unwrap_or((l, ""));
        let t: f64 = t.parse().unwrap_or(0.0);
        if let Some(text) = what.strip_prefix("RX ") {
            for p in parts(text) {
                rx.entry(p.clone()).or_insert(t);
                pending.push(p);
            }
        } else if what == "TX" {
            for p in pending.drain(..) {
                tx.entry(p).or_insert(t);
            }
        }
    }
    let mut ap: std::collections::BTreeMap<String, f64> = Default::default();
    for (at, id, _, name, v) in applied {
        if id != CHAT || !name.starts_with("lines") {
            continue;
        }
        let t = mono0
            + if *at >= inst0 {
                (*at - inst0).as_secs_f64() * 1e3
            } else {
                -(inst0 - *at).as_secs_f64() * 1e3
            };
        let rows = if let J::Array(a) = v { a.clone() } else { vec![v.clone()] };
        for row in rows {
            for p in parts(&line_text(&row)) {
                ap.entry(p).or_insert(t);
            }
        }
    }
    // 每段：[写出→RX, RX→TX, TX→APPLY, APPLY→DRAWN, 合计]
    let mut rows: Vec<[f64; 5]> = vec![];
    for (p, d) in drawn {
        let w: f64 = p[1..].parse().unwrap_or(0.0);
        let (Some(a), Some(b), Some(c)) = (rx.get(p), tx.get(p), ap.get(p)) else {
            continue;
        };
        rows.push([a - w, b - a, c - b, d - c, d - w]);
    }
    if rows.is_empty() {
        note("RESULT 分段：没对上（没有追踪）");
        return;
    }
    let names = ["写出→对话插件收到", "对话插件收到→发完", "发完→主程序应用", "应用→画完"];
    let mut line = format!("RESULT 分段（{} 段对上了）：", rows.len());
    for (i, nm) in names.iter().enumerate() {
        let mut v: Vec<f64> = rows.iter().map(|r| r[i]).collect();
        let (m, w) = stats(&mut v);
        line += &format!("{nm} 中位 {m:.1}、最长 {w:.1}；");
    }
    note(&line);
    rows.sort_by(|a, b| b[4].total_cmp(&a[4]));
    for r in rows.iter().take(5) {
        note(&format!(
            "RESULT 最慢的一段：合计 {:.1} = 收到 {:.1} + 插件 {:.1} + 主程序取 {:.1} + 画 {:.1}",
            r[4], r[0], r[1], r[2], r[3]
        ));
    }
}
