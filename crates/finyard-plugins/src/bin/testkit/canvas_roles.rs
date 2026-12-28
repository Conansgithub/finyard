//! 像素画布的测试插件 `canvas`。
//!
//! 检查经界面的 `cmd` 回调下指令（一行一条，空格分开），插件把发生的事写到标准错误（插件日志），检查按行核对：
//! - `GEOM <视图> <名> <宽> <高> <缩放>`、`BUF <视图> <请求号> ok <段> <宽>x<高> <条高>` 或 `BUF <视图> <请求号> err <码>`、
//!   `ACK <视图> <段> <序号> <ok|why>`、`SENT <视图> <段> <序号>`、`CB <回调名> <参数 JSON>`、`ABANDON <视图> <段>`、
//!   `TRUNC <结果>`、`WROTE <段>`（往哪一段写过像素：超时以后旧段再没被写过就对）。
//!
//! 指令：
//! - `auto <条高>`：收到大小就按这个大小要段（默认开，条高 34）；`auto 0` 关掉
//! - `size <宽> <高> <条高>`：要一段
//! - `draw <条号,条号,…> <#RRGGBB> [set 的 JSON]`：把这几条涂成一个颜色，发一帧
//! - `fill <#RRGGBB>`：整段涂满，发全部条
//! - `raw <整行 JSON>`：原样发一行；里面的 `$buf`、`$view` 换成当前段号、视图
//! - `truncate`：自己对段 `ftruncate` 成 1 字节、成两倍，写下结果
//! - `guard <null|unknown|silent|字…> [记号]`：关之前问一声怎么答（`silent` 睡 800 毫秒再答，算没回话）
//! - `clip <字>`：下一次 `copy` 回调来了就带号写剪贴板；`clipnow <号> <字>` 直接用给的号写
//! - `stream <每帧间隔毫秒> <条数> <帧数>`：真窗口量时延用，每收到 ack 隔多久再发一帧
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use finyard_plugin::serde_json::{Map, Value};
use finyard_plugin::surface::{Ack, CanvasReply, Surface};
use finyard_plugin::{App, Ctx, Error, Guard};

#[derive(Default)]
struct St {
    surf: HashMap<u64, Surface>,
    auto_row_h: u32,
    guard: Guard,
    silent: bool,
    clip: Option<String>,
    /// 量时延：间隔、每帧几条、还剩几帧、颜色在变
    stream: Option<(Duration, u32, u64, u8)>,
    /// 发出的时刻：（段，序号）→ 时刻
    sent_at: HashMap<(u64, u64), Instant>,
    lat: Vec<f64>,
}

fn color(s: &str) -> [u8; 4] {
    let h = s.trim_start_matches('#');
    let n = u32::from_str_radix(h, 16).unwrap_or(0);
    [(n >> 16) as u8, (n >> 8) as u8, n as u8, 255]
}

fn paint(sf: &mut Surface, rows: &[u32], c: [u8; 4]) {
    let Some(m) = sf.mem.as_mut() else { return };
    eprintln!("WROTE {}", m.buf);
    for r in rows {
        for px in m.row_mut(*r).as_chunks_mut::<4>().0 {
            px.copy_from_slice(&c);
        }
    }
}

fn send_frame(st: &mut St, cx: &Ctx<St>, view: u64, rows: Vec<u32>, set: Map<String, Value>) -> Result<(), Error> {
    let Some(sf) = st.surf.get_mut(&view) else { return Ok(()) };
    let buf = sf.mem.as_ref().map_or(0, |m| m.buf);
    let seq = sf.frame(cx, rows, set)?;
    st.sent_at.insert((buf, seq), Instant::now());
    eprintln!("SENT {view} {buf} {seq}");
    Ok(())
}

fn surf(st: &mut St, view: u64) -> &mut Surface {
    st.surf.entry(view).or_insert_with(|| Surface::new(view, "screen"))
}

fn cmd(st: &mut St, cx: &Ctx<St>, view: u64, line: &str) -> Result<(), Error> {
    let w: Vec<&str> = line.split(' ').collect();
    match w.first().copied().unwrap_or("") {
        "auto" => st.auto_row_h = w.get(1).and_then(|x| x.parse().ok()).unwrap_or(0),
        "size" => {
            let n = |i: usize| w.get(i).and_then(|x| x.parse().ok()).unwrap_or(0);
            surf(st, view).want(cx, n(1), n(2), n(3))?;
        }
        "draw" => {
            let rows: Vec<u32> = w.get(1).unwrap_or(&"").split(',').filter_map(|x| x.parse().ok()).collect();
            let c = color(w.get(2).unwrap_or(&"#000000"));
            let set = w
                .get(3..)
                .map(|r| r.join(" "))
                .and_then(|j| finyard_plugin::serde_json::from_str(&j).ok())
                .unwrap_or_default();
            let sf = surf(st, view);
            paint(sf, &rows, c);
            send_frame(st, cx, view, rows, set)?;
        }
        "fill" => {
            let c = color(w.get(1).unwrap_or(&"#000000"));
            let sf = surf(st, view);
            let rows: Vec<u32> = (0..sf.mem.as_ref().map_or(0, |m| m.rows)).collect();
            paint(sf, &rows, c);
            send_frame(st, cx, view, rows, Map::new())?;
        }
        "raw" => {
            let buf = st.surf.get(&view).and_then(|s| s.mem.as_ref()).map_or(0, |m| m.buf);
            let l = line[4..].replace("$buf", &buf.to_string()).replace("$view", &view.to_string());
            cx.send_raw_line(&l)?;
        }
        "truncate" => {
            if let Some(m) = st.surf.get(&view).and_then(|s| s.mem.as_ref()) {
                let fd = m.fd().as_raw_fd();
                let len = m.len() as i64;
                let mut out = vec![];
                for to in [1, len * 2] {
                    // SAFETY: fd 是段的描述符，还开着。
                    let r = unsafe { libc::ftruncate(fd, to) };
                    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    out.push(format!("{to}:{r}:{e}"));
                }
                // SAFETY: 同上；fstat 写进本地结构。
                let mut stt: libc::stat = unsafe { std::mem::zeroed() };
                unsafe { libc::fstat(fd, &mut stt) };
                eprintln!("TRUNC {} size={} len={len}", out.join(" "), stt.st_size);
            }
        }
        "guard" => {
            set_guard(st, &w[1..]);
            // 记进数据目录：新一代起来照样这样答（w_guard_stale）
            if let Some(d) = std::env::var_os("FINYARD_DATA_DIR") {
                let _ = std::fs::write(std::path::Path::new(&d).join("guard"), w[1..].join(" "));
            }
        }
        "clip" => st.clip = Some(w[1..].join(" ")),
        "clipnow" => {
            let token = w.get(1).and_then(|x| x.parse().ok()).unwrap_or(0);
            cx.clip(view, token, &w[2..].join(" "))?;
        }
        "stream" => {
            let n = |i: usize| w.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
            st.stream = Some((Duration::from_millis(n(1)), n(2) as u32, n(3), 0));
            st.lat.clear();
            step_stream(st, cx, view)?;
        }
        other => eprintln!("不认识的指令 {other}"),
    }
    Ok(())
}

fn set_guard(st: &mut St, w: &[&str]) {
    let t = w.first().copied().unwrap_or("null");
    st.silent = t == "silent";
    st.guard = Guard {
        text: (!matches!(t, "null" | "unknown" | "silent")).then(|| t.to_string()),
        state: w.get(1).copied().unwrap_or("").to_string(),
        unknown: t == "unknown",
    };
}

/// 量时延：画下一帧（颜色每帧换），条从第 0 条起。
fn step_stream(st: &mut St, cx: &Ctx<St>, view: u64) -> Result<(), Error> {
    let Some((_, rows, left, shade)) = st.stream else { return Ok(()) };
    if left == 0 {
        st.stream = None;
        let mut l = std::mem::take(&mut st.lat);
        l.sort_by(|a, b| a.total_cmp(b));
        let at = |q: f64| l.get(((l.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
        eprintln!(
            "LAT n={} p50={:.2} p99={:.2} max={:.2}",
            l.len(),
            at(0.5),
            at(0.99),
            l.last().copied().unwrap_or(0.0)
        );
        return Ok(());
    }
    let sf = surf(st, view);
    if !sf.can_draw() {
        return Ok(());
    }
    let n = sf.mem.as_ref().map_or(0, |m| m.rows).min(rows);
    let rows: Vec<u32> = (0..n).collect();
    paint(sf, &rows, [shade, 255 - shade, 128, 255]);
    st.stream = Some((st.stream.unwrap().0, st.stream.unwrap().1, left - 1, shade.wrapping_add(17)));
    send_frame(st, cx, view, rows, Map::new())
}

pub fn canvas() {
    let mut st = St {
        auto_row_h: 34,
        ..Default::default()
    };
    if let Some(d) = std::env::var_os("FINYARD_DATA_DIR")
        && let Ok(g) = std::fs::read_to_string(std::path::Path::new(&d).join("guard"))
    {
        let w: Vec<&str> = g.split(' ').collect();
        set_guard(&mut st, &w);
    }
    App::new(st)
        .on_close(|st, _, view| {
            st.surf.remove(&view);
            Ok(())
        })
        .on_canvas_geom(|st, cx, view, name, w, h, scale| {
            eprintln!("GEOM {view} {name} {w} {h} {scale}");
            if st.auto_row_h > 0 {
                let rh = st.auto_row_h;
                surf(st, view).want(cx, w, h, rh)?;
            }
            Ok(())
        })
        .on_canvas_buf(|st, _, r: CanvasReply| {
            let view = r.view;
            match &r.result {
                Ok(m) => eprintln!("BUF {view} {} ok {} {}x{} {}", r.req, m.buf, m.w, m.h, m.row_h),
                Err((e, t)) => eprintln!("BUF {view} {} err {e} {t}", r.req),
            }
            surf(st, view).on_buf(r);
            Ok(())
        })
        .on_canvas_ack(|st, cx, a: Ack| {
            eprintln!(
                "ACK {} {} {} {}",
                a.view,
                a.buf,
                a.seq,
                if a.ok { "ok" } else { a.why.as_deref().unwrap_or("?") }
            );
            if let Some(t) = st.sent_at.remove(&(a.buf, a.seq)) {
                st.lat.push(t.elapsed().as_secs_f64() * 1e3);
            }
            let view = a.view;
            surf(st, view).on_ack(&a);
            if let Some((every, ..)) = st.stream {
                std::thread::sleep(every);
                step_stream(st, cx, view)?;
            }
            Ok(())
        })
        .every(Duration::from_millis(100), |st, cx| {
            for sf in st.surf.values_mut() {
                let before = sf.abandoned;
                let buf = sf.mem.as_ref().map_or(0, |m| m.buf);
                sf.tick(cx)?;
                if sf.abandoned > before {
                    eprintln!("ABANDON {} {buf}", sf.view);
                }
            }
            Ok(())
        })
        .on_close_check(|st, _, view| {
            if st.silent {
                std::thread::sleep(Duration::from_millis(800));
            }
            eprintln!("CLOSE_CHECK {view}");
            st.guard.clone()
        })
        .on("cmd", |st, cx, view, args| {
            cmd(st, cx, view, args.first().and_then(Value::as_str).unwrap_or(""))
        })
        .on("copy", |st, cx, view, args| {
            eprintln!("CB copy {}", Value::Array(args.to_vec()));
            if let (Some(t), Some(token)) = (st.clip.take(), args.first().and_then(Value::as_u64)) {
                cx.clip(view, token, &t)?;
            }
            Ok(())
        })
        .on("paste", |_, _, _, args| {
            eprintln!("CB paste {}", Value::Array(args.to_vec()));
            Ok(())
        })
        .on("key", |_, _, _, args| {
            eprintln!("CB key {}", Value::Array(args.to_vec()));
            Ok(())
        })
        .on("text", |_, _, _, args| {
            eprintln!("CB text {}", Value::Array(args.to_vec()));
            Ok(())
        })
        .on("mouse", |_, _, _, args| {
            eprintln!("CB mouse {}", Value::Array(args.to_vec()));
            Ok(())
        })
        .on("wheel", |_, _, _, args| {
            eprintln!("CB wheel {}", Value::Array(args.to_vec()));
            Ok(())
        })
        .on("focus", |_, _, _, args| {
            eprintln!("CB focus {}", Value::Array(args.to_vec()));
            Ok(())
        })
        .run();
}
