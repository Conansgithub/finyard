//! 从外面量 finyard 的测试工具（第 1 步工序 2 的检查）。不随程序发行。
//!
//! 用法：`finyard-probe <检查> <dist 目录> <临时目录>`
//! dist 目录里是 `finyard` 和 `plugins/`，和发行时的摆法一样。每次启动都用临时目录下新建的 `FINYARD_HOME`。
//! 每条检查都写成「承诺不成立就失败」：退出码 0 过、1 不过、3 作废（量的期间屏幕锁了，或者测试窗口被整个挡住了）。
//! 每个会等的步骤都有总时限，到点算不过，收掉进程退出。

mod cg;
mod pixels;
mod session;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use session::{Session, mono_ms};

type R = Result<(), String>;

/// 内置示例插件（任务 15）。
const EXAMPLE: &str = "finyard.example";

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    // 数像素只读一张图，不起主程序，也不管屏幕锁没锁。
    if a.len() == 2 && a[0] == "pixels" {
        std::process::exit(match pixels_cmd(Path::new(&a[1])) {
            Ok(()) => 0,
            Err(e) => {
                println!("出错：{e}");
                1
            }
        });
    }
    // 测试屏在不在（accept.sh 开头用）：不起主程序，不管屏幕锁没锁。找不到退出码 4
    if a.len() == 1 && a[0] == "screen" {
        let want = cg::screen_name();
        match cg::screen_names() {
            Ok(names) if names.iter().any(|n| n.contains(&want)) => {
                println!("测试屏：名字含「{want}」的那块。现有的屏幕：{names:?}");
                std::process::exit(0);
            }
            Ok(names) => {
                println!("找不到名字含「{want}」的屏幕（FINYARD_ACCEPT_SCREEN 没设时找「Built-in」）。现有的屏幕：{names:?}");
                std::process::exit(4);
            }
            Err(e) => {
                println!("查屏幕失败：{e}");
                std::process::exit(1);
            }
        }
    }
    if a.len() != 3 {
        eprintln!(
            "用法：finyard-probe pixels <图> | screen | <preflight|appear|mem|firstexec|splitdrag|focus|reopen|badlayout|single|theme|resources|shot|shotcovered|presented|wenable|wkill|whang|clickfollow|memplug|wconfirm|wnotice|wmanager|wexample|front|covervoid|soak> <dist 目录> <临时目录>"
        );
        std::process::exit(64);
    }
    let (check, dist, tmp) = (a[0].as_str(), PathBuf::from(&a[1]), PathBuf::from(&a[2]));
    // 只给调试检查本身用：锁屏下也跑，结果一律不算数。
    let dry = std::env::var("FINYARD_PROBE_DRY").is_ok_and(|v| v == "1");
    if dry {
        println!("试跑（FINYARD_PROBE_DRY=1）：结果不算数");
    }
    if cg::screen_locked() && !dry {
        println!("作废：开始时屏幕是锁着的");
        std::process::exit(3);
    }
    let r = match check {
        // 只查屏幕没锁（上面已查），给 accept.sh 开头用。
        "preflight" => Ok(()),
        "appear" => appear(&dist, &tmp),
        "mem" => mem(&dist, &tmp),
        "firstexec" => firstexec(&dist, &tmp),
        "splitdrag" => splitdrag(&dist, &tmp),
        "focus" => focus(&dist, &tmp),
        "reopen" => reopen(&dist, &tmp),
        "badlayout" => badlayout(&dist, &tmp),
        "single" => single(&dist, &tmp),
        "theme" => theme(&dist, &tmp),
        "resources" => resources(&dist, &tmp),
        "shot" => shot(&dist, &tmp),
        "shotcovered" => shot_covered(&dist, &tmp),
        "presented" => presented(&dist, &tmp),
        // 任务 12：核心接到界面上以后，要真窗口的几项
        "wenable" => wenable(&dist, &tmp),
        "wkill" => wkill(&dist, &tmp),
        "whang" => whang(&dist, &tmp),
        "clickfollow" => clickfollow(&dist, &tmp),
        "memplug" => memplug(&dist, &tmp),
        "wconfirm" => wconfirm(&dist, &tmp),
        "wnotice" => wnotice(&dist, &tmp),
        "wmanager" => wmanager(&dist, &tmp),
        "wexample" => wexample(&dist, &tmp),
        // 任务 16
        "front" => front(&dist, &tmp),
        "covervoid" => covervoid(&dist, &tmp),
        "soak" => soak(&dist, &tmp),
        // 任务 23（C3）
        "panic" => panic_release(&dist, &tmp),
        // 第 2 步收尾：真窗口里走出来的
        "wclose" => wclose(&dist, &tmp),
        _ => Err(format!("不认识的检查 {check}")),
    };
    if cg::screen_locked() && !dry {
        println!("作废：量的期间屏幕锁了");
        std::process::exit(3);
    }
    // 窗口被整个挡住时系统不让画，量的条件不成立（F1），和锁屏一样作废。
    if session::OCCLUDED.load(std::sync::atomic::Ordering::SeqCst) && !dry {
        if let Err(e) = &r {
            println!("（本来的结果：不过：{e}）");
        }
        println!("作废：量的期间测试窗口被整个挡住了（主程序打了 OCCLUDED true）");
        std::process::exit(3);
    }
    match r {
        Ok(()) => println!("结果：过"),
        Err(e) => {
            println!("结果：不过：{e}");
            std::process::exit(1);
        }
    }
}

fn fresh_home(tmp: &Path, name: &str) -> PathBuf {
    let h = tmp.join(format!("home-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&h);
    std::fs::create_dir_all(&h).expect("建临时 FINYARD_HOME");
    h
}

fn exe(dist: &Path) -> PathBuf {
    dist.join("finyard")
}

fn ensure(ok: bool, msg: impl Into<String>) -> R {
    if ok { Ok(()) } else { Err(msg.into()) }
}

// ---- 启动到窗口出现（F2）、第一次执行 ----

/// 从启动到 `CGWindowListCopyWindowInfo` 第一次列出这个进程的窗口，毫秒。每 10 毫秒查一次，最多 10 秒。
fn time_to_window(exe: &Path, home: &Path) -> Result<f64, String> {
    let t0 = mono_ms();
    let mut child = std::process::Command::new(exe)
        .env("FINYARD_HOME", home)
        .env("FINYARD_TEST_SCREEN", crate::cg::screen_name())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("起不来：{e}"))?;
    let pid = child.id() as i32;
    let r = loop {
        match cg::has_window(pid) {
            Err(e) => break Err(e),
            Ok(true) => break Ok(mono_ms() - t0),
            Ok(false) => {}
        }
        if let Ok(Some(s)) = child.try_wait() {
            break Err(format!("窗口出现前就退出了：{s}"));
        }
        if mono_ms() - t0 > 10_000.0 {
            break Err("10 秒内没看到窗口".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = child.kill();
    let _ = child.wait();
    r
}

fn appear(dist: &Path, tmp: &Path) -> R {
    // 先跑一次不计数：保证这个可执行文件已经执行过，量的是平常的启动（第一次执行另有一项）。
    let warm = time_to_window(&exe(dist), &fresh_home(tmp, "appear-warm"))?;
    println!("热身（不计）：{warm:.1} ms");
    let mut worst: f64 = 0.0;
    for i in 1..=5 {
        let ms = time_to_window(&exe(dist), &fresh_home(tmp, &format!("appear{i}")))?;
        println!("第 {i} 次：{ms:.1} ms");
        worst = worst.max(ms);
    }
    println!("最大 {worst:.1} ms，线 500 ms");
    ensure(worst <= 500.0, format!("最大 {worst:.1} ms 超过 500 ms"))
}

fn firstexec(dist: &Path, tmp: &Path) -> R {
    // 每次拷成一个新文件名（新的 inode），系统没执行过它。插件目录跟着放在旁边。
    for i in 1..=5 {
        let d = tmp.join(format!("first-{i}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        let stamp = format!(
            "{}{i}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let new_exe = d.join(format!("finyard-{stamp}"));
        std::fs::copy(exe(dist), &new_exe).map_err(|e| e.to_string())?;
        // 任务 12 起主程序要旁边的 finyard-watcher（它也是没执行过的新文件）
        std::fs::copy(dist.join("finyard-watcher"), d.join("finyard-watcher")).map_err(|e| e.to_string())?;
        copy_dir(&dist.join("plugins"), &d.join("plugins"))?;
        let ms = time_to_window(&new_exe, &fresh_home(tmp, &format!("first{i}")))?;
        println!("第 {i} 次（{}）：{ms:.1} ms", new_exe.file_name().unwrap_or_default().to_string_lossy());
        let _ = std::fs::remove_dir_all(&d);
    }
    println!("只记数，不设线");
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> R {
    std::fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for e in std::fs::read_dir(from).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()))?;
        } else {
            std::fs::copy(&p, to.join(e.file_name())).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

// ---- 内存，没有插件（F2） ----

fn mem(dist: &Path, tmp: &Path) -> R {
    let mut worst = 0u64;
    for i in 1..=3 {
        let home = fresh_home(tmp, &format!("mem{i}"));
        let mut child = std::process::Command::new(exe(dist))
            .arg("--no-builtin")
            .env("FINYARD_HOME", &home)
            .env("FINYARD_TEST_SCREEN", crate::cg::screen_name())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("起不来：{e}"))?;
        let t0 = mono_ms();
        // 等到第 15 秒（从启动算）。
        std::thread::sleep(Duration::from_millis(15_000));
        let at = mono_ms() - t0;
        let fp = cg::footprint(child.id() as i32);
        let alive = matches!(child.try_wait(), Ok(None));
        let _ = child.kill();
        let _ = child.wait();
        ensure(alive, "主程序在第 15 秒之前退出了")?;
        let fp = fp.ok_or("查不到 ri_phys_footprint")?;
        println!(
            "第 {i} 次：第 {:.1} 秒 ri_phys_footprint = {fp} 字节 = {:.1} MB",
            at / 1e3,
            fp as f64 / 1048576.0
        );
        worst = worst.max(fp);
    }
    let line = 90 * 1024 * 1024;
    println!("最大 {worst} 字节，线 {line} 字节（90 MB，MB 按 1024×1024 字节）");
    ensure(worst <= line, format!("最大 {:.1} MB 超过 90 MB", worst as f64 / 1048576.0))
}

// ---- 用测试命令的几项 ----

type Rects = Vec<(u64, [f32; 4])>;

fn panes(s: &mut Session) -> Result<(Rects, Vec<[f32; 4]>), String> {
    let lines = s.cmd("panes")?;
    let parse4 = |t: &str| -> Result<[f32; 4], String> {
        let v: Vec<f32> = t
            .split(',')
            .map(|x| x.parse::<f32>().map_err(|e| format!("{t}：{e}")))
            .collect::<Result<_, _>>()?;
        v.try_into().map_err(|_| format!("不是 4 个数：{t}"))
    };
    let mut rects = vec![];
    let mut divs = vec![];
    for l in &lines {
        if let Some(rest) = l.strip_prefix("PANES ") {
            for item in rest.split_whitespace().skip(1) {
                let (id, r) = item.split_once(':').ok_or("PANES 格式不对")?;
                rects.push((id.parse().map_err(|_| "分区编号不对")?, parse4(r)?));
            }
        }
        if let Some(rest) = l.strip_prefix("DIVIDERS") {
            for item in rest.split_whitespace() {
                let mut it = item.split(':');
                it.next();
                divs.push(parse4(it.next().ok_or("DIVIDERS 格式不对")?)?);
            }
        }
    }
    Ok((rects, divs))
}

fn focused(s: &mut Session) -> Result<u64, String> {
    s.cmd("focused")?
        .iter()
        .find_map(|l| l.strip_prefix("FOCUSED "))
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| "focused 没有回答".into())
}

fn expect_rects(got: &Rects, want: &[(u64, [f32; 4])], what: &str) -> R {
    println!("{what}：{got:?}");
    ensure(got == want, format!("{what} 不对：要 {want:?}，得到 {got:?}"))
}

fn center(r: [f32; 4]) -> (f32, f32) {
    (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0)
}

/// 分区区域：1200×800 的窗口四周各留一条缝宽 g 的桌面（E1），分区之间也是 g。
/// 要证明的：拖分隔线，分区的位置和大小跟着变，算得对；拖过头停在最小尺寸。
/// 任务 16：默认排法的分区 0 放着插件管理（最小宽 480），会挡住「停在 160×100」那一步。
/// 所以这一段用 `--no-builtin` 起，分区里都是空的，只受 160×100 管；放着插件时停在插件的最小尺寸，另由 `splitmin` 那一段查。
fn splitdrag(dist: &Path, tmp: &Path) -> R {
    splitdrag_empty(dist, tmp)?;
    splitdrag_min(dist, tmp)
}

fn splitdrag_empty(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "splitdrag");
    let mut s = Session::start(&exe(dist), &home, &["--no-builtin"], Duration::from_secs(60))?;
    s.ready()?;
    let g = theme_num(&mut s, "divider-width")?;
    ensure(g > 0.0, "divider-width 不大于 0")?;
    let (aw, ah) = (1200.0 - 2.0 * g, 800.0 - 2.0 * g);
    let mark = s.tick_mark();
    s.cmd("split 0 lr")?;
    s.cmd("split 1 tb")?;
    let (r, d) = panes(&mut s)?;
    // 左右切：去掉缝后一半一半；右边再上下切。
    let w0 = ((aw - g) / 2.0).round();
    let h1 = ((ah - g) / 2.0).round();
    expect_rects(
        &r,
        &[
            (0, [g, g, w0, ah]),
            (1, [g + w0 + g, g, aw - g - w0, h1]),
            (2, [g + w0 + g, g + h1 + g, aw - g - w0, ah - g - h1]),
        ],
        "切成三块",
    )?;
    // 竖缝的中线拖到 x=400：左边宽 400 - g - g/2。
    let (x, y) = center(d[0]);
    s.cmd(&format!("drag {x} {y} 400 {y}"))?;
    let (_, d) = panes(&mut s)?;
    // 右边的横缝中线拖到 y=300：右上高 300 - g - g/2。
    let (x, y) = center(d[1]);
    s.cmd(&format!("drag {x} {y} {x} 300"))?;
    let (r, d) = panes(&mut s)?;
    let w0 = 400.0 - g - g / 2.0;
    let h1 = 300.0 - g - g / 2.0;
    let xr = g + w0 + g;
    expect_rects(
        &r,
        &[
            (0, [g, g, w0, ah]),
            (1, [xr, g, aw - g - w0, h1]),
            (2, [xr, g + h1 + g, aw - g - w0, ah - g - h1]),
        ],
        "拖两条分隔线",
    )?;
    // 拖过头：停在最小尺寸 160×100。
    let (x, y) = center(d[0]);
    s.cmd(&format!("drag {x} {y} 5 {y}"))?;
    let (_, d) = panes(&mut s)?;
    let (x, y) = center(d[1]);
    s.cmd(&format!("drag {x} {y} {x} 5000"))?;
    let (r, _) = panes(&mut s)?;
    let xr = g + 160.0 + g;
    expect_rects(
        &r,
        &[
            (0, [g, g, 160.0, ah]),
            (1, [xr, g, aw - g - 160.0, ah - g - 100.0]),
            (2, [xr, g + ah - 100.0, aw - g - 160.0, 100.0]),
        ],
        "拖到最小尺寸",
    )?;
    s.cmd("close 1")?;
    let (r, _) = panes(&mut s)?;
    expect_rects(&r, &[(0, [g, g, 160.0, ah]), (2, [xr, g, aw - g - 160.0, ah])], "关掉右上")?;
    // 留半秒让最后的重画也落在量的范围里。
    std::thread::sleep(Duration::from_millis(500));
    let gap = s.tick_max_gap(mark)?;
    println!("这期间 {} 个 TICK，最大间隔 {gap:.1} ms，线 50 ms", s.tick_mark() - mark);
    s.quit()?;
    ensure(gap <= 50.0, format!("TICK 最大间隔 {gap:.1} ms 超过 50 ms"))
}

/// 分区里放着有最小尺寸的插件：拖到它的最小尺寸就停（E1）。插件管理最小宽 480（默认排法在分区 0），
/// 示例插件最小 320×240（放进右上那块）。最小尺寸从两个插件的清单里读，不写死。
fn splitdrag_min(dist: &Path, tmp: &Path) -> R {
    let min_of = |dir: &str| -> Result<(f32, f32), String> {
        let t = std::fs::read_to_string(dist.join("plugins").join(dir).join("plugin.toml")).map_err(|e| e.to_string())?;
        let get = |k: &str| {
            t.lines()
                .filter_map(|l| l.split_once('='))
                .find(|(a, _)| a.trim() == k)
                .and_then(|(_, v)| v.trim().parse::<f32>().ok())
                .ok_or(format!("{dir}/plugin.toml 里没有 {k}"))
        };
        Ok((get("min_width")?, get("min_height")?))
    };
    let (mgr_w, _) = min_of("manager")?;
    let (_, ex_h) = min_of("example")?;
    println!("插件管理最小宽 {mgr_w}，示例插件最小高 {ex_h}");
    ensure(mgr_w > 160.0 && ex_h > 100.0, "插件的最小尺寸不比 160×100 大，这一段查不出东西")?;
    let home = fresh_home(tmp, "splitmin");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    presented_of(&mut s, "finyard.manager", Duration::from_secs(5))?;
    let g = theme_num(&mut s, "divider-width")?;
    let (aw, ah) = (1200.0 - 2.0 * g, 800.0 - 2.0 * g);
    s.cmd("split 0 lr")?;
    s.cmd("split 1 tb")?;
    s.cmd(&format!("pick 1 {EXAMPLE}"))?;
    presented_of(&mut s, EXAMPLE, Duration::from_secs(5))?;
    // 竖缝往左拖过头：分区 0（插件管理）停在 480；横缝往上拖过头：分区 1（示例插件）停在 240
    let (_, d) = panes(&mut s)?;
    let (x, y) = center(d[0]);
    s.cmd(&format!("drag {x} {y} 5 {y}"))?;
    let (_, d) = panes(&mut s)?;
    let (x, y) = center(d[1]);
    s.cmd(&format!("drag {x} {y} {x} 5"))?;
    let (r, _) = panes(&mut s)?;
    let xr = g + mgr_w + g;
    let result = expect_rects(
        &r,
        &[
            (0, [g, g, mgr_w, ah]),
            (1, [xr, g, aw - g - mgr_w, ex_h]),
            (2, [xr, g + ex_h + g, aw - g - mgr_w, ah - g - ex_h]),
        ],
        "放着插件时拖过头",
    );
    s.quit()?;
    result
}

/// 换主题（任务 12 起由核心办）：命令回 OK 时界面不一定已经画上，等它打出 THEME。
fn switch_theme(s: &mut Session, id: &str) -> R {
    let lines = s.cmd(&format!("theme {id}"))?;
    if !lines.iter().any(|l| l.starts_with(&format!("THEME {id} "))) {
        let l = s.wait_for("THEME ", Duration::from_secs(3))?.ok_or(format!("换成 {id} 后 3 秒没有 THEME"))?;
        ensure(l.starts_with(&format!("THEME {id} ")), format!("换成 {id} 后画上的是：{l}"))?;
    }
    Ok(())
}

fn theme_num(s: &mut Session, k: &str) -> Result<f32, String> {
    theme_nums(s)?.get(k).and_then(|v| v.parse::<f32>().ok()).ok_or(format!("主题里没有 {k}"))
}

/// 主题里的尺寸，从 `theme` 命令的读回里取。
fn theme_nums(s: &mut Session) -> Result<std::collections::HashMap<String, String>, String> {
    let lines = s.cmd("theme")?;
    let l = lines.iter().find_map(|l| l.strip_prefix("THEME ")).ok_or("theme 没有回答")?;
    Ok(l.split_whitespace()
        .skip(1)
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect())
}

fn focus(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "focus");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    s.cmd("split 0 lr")?;
    s.cmd("split 1 tb")?;
    let t = theme_nums(&mut s)?;
    let n = |k: &str| t.get(k).and_then(|v| v.parse::<f32>().ok()).ok_or(format!("主题里没有 {k}"));
    let (bar, unit) = (n("title-bar-height")?, n("unit")?);
    let (r, _) = panes(&mut s)?;
    let rect = |id: u64| r.iter().find(|(p, _)| *p == id).map(|(_, r)| *r).ok_or(format!("没有分区 {id}"));
    // 标题栏里从右数第 k 个图标按钮（0 是「关」，2 是「上下切」）的中心。
    // 按钮 24×24（unit 的 6 倍），紧挨着排，最右一个离纸的右边 unit 的 2 倍（见 main.slint 的 TitleButton）。
    let button = |r: [f32; 4], k: f32| {
        let w = unit * 6.0;
        (r[0] + r[2] - unit * 2.0 - k * w - w / 2.0, r[1] + bar / 2.0)
    };
    println!("开始：选中 {}", focused(&mut s)?);
    // 1 的标题栏（标题文字那里）
    let r1 = rect(1)?;
    s.cmd(&format!("clickxy {} {}", r1[0] + 60.0, r1[1] + bar / 2.0))?;
    let f = focused(&mut s)?;
    println!("点分区 1 的标题栏：选中 {f}");
    ensure(f == 1, "点分区 1 的标题栏后选中的不是 1")?;
    // 2 的内容区
    let r2 = rect(2)?;
    s.cmd(&format!("clickxy {} {}", r2[0] + r2[2] / 2.0, r2[1] + r2[3] / 2.0))?;
    let f = focused(&mut s)?;
    println!("点分区 2 的内容区：选中 {f}");
    ensure(f == 2, "点分区 2 的内容区后选中的不是 2")?;
    // 0 的「上下切」按钮：选中变成 0，并且恰好切了一次（3 块变 4 块）。
    let (bx, by) = button(rect(0)?, 2.0);
    s.cmd(&format!("clickxy {bx} {by}"))?;
    let f = focused(&mut s)?;
    let (r, _) = panes(&mut s)?;
    println!("点分区 0 的「上下切」按钮 ({bx},{by})：选中 {f}，分区 {:?}", r);
    ensure(f == 0, "点分区 0 的按钮后选中的不是 0")?;
    ensure(r.len() == 4, format!("按钮的动作不是恰好一次：分区数 {}（要 4）", r.len()))?;
    let r0 = r.iter().find(|(p, _)| *p == 0).ok_or("没有分区 0")?.1;
    ensure(r.iter().any(|(p, q)| *p == 3 && q[1] > r0[1] && q[0] == r0[0]), "新分区 3 不在分区 0 下面")?;
    // 1 的「换插件」按钮：这一步不做事，只看选中。
    let (bx, by) = button(rect(1)?, 1.0);
    s.cmd(&format!("clickxy {bx} {by}"))?;
    let f = focused(&mut s)?;
    let (r, _) = panes(&mut s)?;
    println!("点分区 1 的「换插件」按钮：选中 {f}，分区数 {}", r.len());
    ensure(f == 1 && r.len() == 4, "点分区 1 的「换插件」后选中或分区数不对")?;
    s.quit()
}

fn snapshot_state(s: &mut Session) -> Result<(Rects, u64, String), String> {
    let (r, _) = panes(s)?;
    let f = focused(s)?;
    let t = s.cmd("theme")?.into_iter().find(|l| l.starts_with("THEME ")).ok_or("theme 没有回答")?;
    Ok((r, f, t))
}

fn reopen(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "reopen");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    s.cmd("split 0 lr")?;
    s.cmd("split 1 tb")?;
    let (_, d) = panes(&mut s)?;
    let (x, y) = center(d[0]);
    s.cmd(&format!("drag {x} {y} 333 {y}"))?;
    switch_theme(&mut s, "finyard.dark")?;
    let (r, _) = panes(&mut s)?;
    let c = r.iter().find(|(p, _)| *p == 2).ok_or("没有分区 2")?.1;
    s.cmd(&format!("clickxy {} {}", c[0] + 50.0, c[1] + 50.0))?;
    let before = snapshot_state(&mut s)?;
    println!("关之前：{before:?}");
    s.quit()?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    let after = snapshot_state(&mut s)?;
    println!("再开后：{after:?}");
    s.quit()?;
    ensure(before == after, "再开后排法或主题和关之前不一样")?;
    ensure(before.2.starts_with("THEME finyard.dark "), "关之前主题没换成深色，这条检查没意义")
}

fn badlayout(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "badlayout");
    let bad = b"{\"version\":1,\"tree\":{\"split\":\"lr\",\"ratio\":0.5,\"first\":{\"pane\":1}";
    std::fs::write(home.join("layout.json"), bad).map_err(|e| e.to_string())?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    let (r, _) = panes(&mut s)?;
    let g = theme_num(&mut s, "divider-width")?;
    s.quit()?;
    // 一块分区，四周各留一条缝宽的桌面
    expect_rects(&r, &[(0, [g, g, 1200.0 - 2.0 * g, 800.0 - 2.0 * g])], "默认排法")?;
    let names: Vec<String> = std::fs::read_dir(&home)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    println!("FINYARD_HOME 里：{names:?}");
    let bad_file = names
        .iter()
        .find(|n| n.starts_with("layout.json.bad-"))
        .ok_or("没有 layout.json.bad-<时间> 文件")?;
    let kept = std::fs::read(home.join(bad_file)).map_err(|e| e.to_string())?;
    ensure(kept == bad, "坏文件改名后内容变了")?;
    let log = std::fs::read_to_string(home.join("logs/host.log")).map_err(|e| e.to_string())?;
    let line = log
        .lines()
        .find(|l| l.contains("layout.json 坏了"))
        .ok_or("host.log 里没有 layout.json 坏了的那一行")?;
    println!("日志：{line}");
    ensure(line.contains(bad_file.as_str()), "日志里没写原文件改名到哪")
}

/// 一个文件的路径、大小、修改时间（纳秒）、内容。
type FileState = (PathBuf, u64, i128, Vec<u8>);

/// 目录里每个文件的状态。
fn tree_state(dir: &Path) -> Result<Vec<FileState>, String> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).map_err(|e| e.to_string())?.flatten() {
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
            if m.is_dir() {
                stack.push(p.clone());
            }
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i128);
            let bytes = if m.is_file() { std::fs::read(&p).map_err(|e| e.to_string())? } else { vec![] };
            out.push((p, m.len(), mtime, bytes));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn single(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "single");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    // 先切一下、等存完，FINYARD_HOME 里就有 layout.json；之后第一个主程序闲着，不再写。
    s.cmd("split 0 lr")?;
    std::thread::sleep(Duration::from_millis(1500));
    let before = tree_state(&home)?;
    println!(
        "第一个主程序在跑，FINYARD_HOME 里 {} 项：{:?}",
        before.len(),
        before.iter().map(|e| e.0.strip_prefix(&home).unwrap_or(&e.0).to_path_buf()).collect::<Vec<_>>()
    );
    let mut second = std::process::Command::new(exe(dist))
        .env("FINYARD_HOME", &home)
        .env("FINYARD_TEST_SCREEN", crate::cg::screen_name())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = second.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if t0.elapsed() > Duration::from_secs(10) {
            let _ = second.kill();
            let _ = second.wait();
            return Err("第二个主程序 10 秒内没退出".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = second.wait_with_output().map_err(|e| e.to_string())?;
    println!(
        "第二个主程序：退出码 {:?}，标准错误「{}」",
        status.code(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let after = tree_state(&home)?;
    s.quit()?;
    ensure(status.code() == Some(2), "第二个主程序的退出码不是 2")?;
    ensure(before == after, "第二个主程序启动前后 FINYARD_HOME 里的文件不一样")
}

/// `theme.toml` 里 `[colors]` 的值，按 `key=#rrggbb` 排成和 `theme` 读回一样的顺序。
fn toml_colors(path: &Path) -> Result<Vec<(String, String)>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}：{e}", path.display()))?;
    Ok(text
        .lines()
        .filter_map(|l| l.split_once('='))
        .filter_map(|(k, v)| {
            let v = v.trim().trim_matches('"');
            v.starts_with('#').then(|| (k.trim().to_string(), v.to_lowercase()))
        })
        .collect())
}

fn check_colors(readback: &std::collections::HashMap<String, String>, want: &[(String, String)], what: &str) -> R {
    for (k, v) in want {
        ensure(readback.get(k) == Some(v), format!("{what}：{k} 主窗口上是 {:?}，要 {v}", readback.get(k)))?;
    }
    println!("{what}：主窗口上 {} 个颜色都对", want.len());
    Ok(())
}

fn theme(dist: &Path, tmp: &Path) -> R {
    // 自己的 dist：多放一个少写了 call 的主题插件。
    let d = tmp.join(format!("dist-theme-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    copy_dir(dist, &d)?;
    let partial = d.join("plugins/partial");
    std::fs::create_dir_all(&partial).map_err(|e| e.to_string())?;
    std::fs::write(
        partial.join("plugin.toml"),
        "id = \"test.partial\"\nname = \"少一项\"\nversion = \"0\"\n[theme]\nfile = \"theme.toml\"\n",
    )
    .map_err(|e| e.to_string())?;
    let dark_text = std::fs::read_to_string(d.join("plugins/dark/theme.toml")).map_err(|e| e.to_string())?;
    let partial_text: String = dark_text.lines().filter(|l| !l.starts_with("call =")).map(|l| format!("{l}\n")).collect();
    ensure(partial_text.len() < dark_text.len(), "没能从深色里去掉 call")?;
    std::fs::write(partial.join("theme.toml"), partial_text).map_err(|e| e.to_string())?;

    let light = toml_colors(&d.join("plugins/light/theme.toml"))?;
    let dark = toml_colors(&d.join("plugins/dark/theme.toml"))?;
    let home = fresh_home(tmp, "theme");
    let mut s = Session::start(&exe(&d), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    check_colors(&theme_nums(&mut s)?, &light, "开始（浅色）")?;
    switch_theme(&mut s, "finyard.dark")?;
    check_colors(&theme_nums(&mut s)?, &dark, "换成深色后")?;
    switch_theme(&mut s, "test.partial")?;
    let rb = theme_nums(&mut s)?;
    let mut want: Vec<(String, String)> = dark.iter().filter(|(k, _)| k != "call").cloned().collect();
    want.push(("call".into(), light.iter().find(|(k, _)| k == "call").ok_or("浅色里没有 call")?.1.clone()));
    check_colors(&rb, &want, "换成少写 call 的主题后（call 应是浅色的值）")?;
    switch_theme(&mut s, "finyard.light")?;
    check_colors(&theme_nums(&mut s)?, &light, "换回浅色后")?;
    let settings = std::fs::read_to_string(home.join("settings.json")).map_err(|e| e.to_string())?;
    println!("settings.json：{}", settings.replace('\n', ""));
    s.quit()?;
    let log = std::fs::read_to_string(home.join("logs/host.log")).map_err(|e| e.to_string())?;
    let line = log
        .lines()
        .find(|l| l.contains("test.partial") && l.contains("[colors] call，"))
        .ok_or("host.log 里没有少写 call 的日志")?;
    println!("日志：{line}");
    let _ = std::fs::remove_dir_all(&d);
    ensure(settings.contains("finyard.light"), "settings.json 里的主题不是最后换的浅色")
}

/// 主程序自己起的线程数、打开的文件数、footprint。文件数、内存用测试命令 `fds`、`mem`；线程数见 `own_threads`。
fn measure(s: &mut Session, tmp: &Path) -> Result<(i64, i64, i64), String> {
    let get = |s: &mut Session, c: &str, p: &str| -> Result<i64, String> {
        s.cmd(c)?
            .iter()
            .find_map(|l| l.strip_prefix(p))
            .and_then(|v| v.trim().parse().ok())
            .ok_or(format!("{c} 没有回答"))
    };
    let threads = own_threads(s.pid(), tmp)?;
    Ok((threads, get(s, "fds", "FDS ")?, get(s, "mem", "MEM ")?))
}

/// 主程序自己起的线程数（任务 16 后一半，协调者定）。测试命令 `threads` 数的是全部线程，里面有系统的 GCD worker：
/// 它们由系统按负载增减，闲着 40 秒就从 6 条变成 3 条，不是我们起的。
/// 做法：用系统自带的 `sample` 抓 1 秒调用栈（每 100 毫秒一次），数每条线程最底下那一帧不是 `start_wqthread` 的。
/// 按线程从哪起分，不按名字：我们自己起的线程不管有没有名字都从 `thread_start` 起，主线程从 `start` 起，都算。
/// `sample` 抓栈时会让主程序停一下，所以量的这 1 秒里的 TICK 间隔不能拿来判 50 毫秒（`resources`、`soak` 不判它）。
fn own_threads(pid: i32, tmp: &Path) -> Result<i64, String> {
    let file = tmp.join(format!("sample-{}-{pid}.txt", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let mut c = std::process::Command::new("/usr/bin/sample")
        .args([pid.to_string().as_str(), "1", "100", "-file"])
        .arg(&file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("sample：{e}"))?;
    let t0 = Instant::now();
    let st = loop {
        if let Some(st) = c.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if t0.elapsed() > Duration::from_secs(15) {
            let _ = c.kill();
            let _ = c.wait();
            return Err("sample 15 秒没结束".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = std::fs::read_to_string(&file).map_err(|e| format!("sample 的输出：{e}"))?;
    let _ = std::fs::remove_file(&file);
    ensure(st.success(), format!("sample 退出码不是 0：{st}"))?;
    let n = count_own_threads(&text);
    ensure(n > 0, "sample 的输出里一条线程都没认出来")?;
    Ok(n)
}

/// `sample` 输出里「    10 Thread_123: 名字」这一行的下一行是这条线程最底下那一帧。
fn count_own_threads(text: &str) -> i64 {
    let lines: Vec<&str> = text.lines().collect();
    let is_thread = |l: &str| {
        let t = l.trim_start();
        t.split_once(' ')
            .is_some_and(|(n, rest)| n.parse::<u64>().is_ok() && rest.trim_start().starts_with("Thread_"))
    };
    lines
        .iter()
        .enumerate()
        .filter(|(i, l)| is_thread(l) && lines.get(i + 1).is_some_and(|n| !n.contains("start_wqthread")))
        .count() as i64
}

/// 等主程序稳住，返回那时的 (线程, 文件, 内存)（任务 16）。
/// 「稳住」：status 里每个有进程的插件都是 running，并且之后连着 6 次（每次量线程要抓 1 秒栈，再隔 500 毫秒，共约 10 秒）
/// 线程数（`own_threads`）和打开的文件数都一样。最多等 `limit`，等不到算失败。
fn settle(s: &mut Session, tmp: &Path, limit: Duration) -> Result<(i64, i64, i64), String> {
    let end = Instant::now() + limit;
    let quiet = s.is_quiet();
    s.quiet(true);
    let mut last: Option<(i64, i64)> = None;
    let mut same = 0;
    let r = loop {
        if Instant::now() > end {
            break Err(format!("{} 秒内没稳住（最后 {last:?}，连着一样 {same} 次）", limit.as_secs()));
        }
        let st = s.cmd("status")?;
        let plugs: Vec<&String> = st.iter().filter(|l| l.starts_with("STATUS ")).collect();
        let running = !plugs.is_empty() && plugs.iter().all(|l| l.contains(" pid=null") || l.split_whitespace().nth(2) == Some("running"));
        let m = measure(s, tmp)?;
        if running && last == Some((m.0, m.1)) {
            same += 1;
        } else {
            same = 0;
        }
        last = running.then_some((m.0, m.1));
        if same >= 5 {
            break Ok(m);
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    s.quiet(quiet);
    r
}

/// `resources` 预热时切出再关掉的次数。
const WARM: u64 = 5;

fn resources(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "resources");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(300))?;
    s.ready()?;
    // 预热（任务 16 后一半，固定这几步）：切出一块再关掉，做 5 次；换成深色、再换回浅色。
    // 画过几帧以后，2 倍缩放下整窗的画布（一块约 15 MB）才分配齐；不预热，开始的内存取在画布分配之前，结束时就多出约 30 MB。
    s.quiet(true);
    for i in 1..=WARM {
        s.cmd("split 0 lr")?;
        s.cmd(&format!("close {i}"))?;
    }
    switch_theme(&mut s, "finyard.dark")?;
    switch_theme(&mut s, "finyard.light")?;
    s.quiet(false);
    println!("预热：切出再关掉 {WARM} 次，换深色、换回浅色");
    // 内置插件都在跑、线程数稳住以后再取开始的值（任务 16：以前只等 2 秒，插件管理还在起，线程数还没稳）。
    let start = settle(&mut s, tmp, Duration::from_secs(40))?;
    println!("稳住了：每个有进程的插件都是 running，连着 6 次线程数（只数主程序自己起的）、文件数没变");
    println!("开始：线程 {}，打开的文件 {}，内存 {} 字节", start.0, start.1, start.2);
    s.quiet(true);
    // 切 200 次、关 200 次：每次切出一块新的再关掉。
    for i in 0..200u64 {
        s.cmd("split 0 lr")?;
        s.cmd(&format!("close {}", i + 1 + WARM))?;
    }
    for i in 0..200 {
        switch_theme(&mut s, if i % 2 == 0 { "finyard.dark" } else { "finyard.light" })?;
    }
    s.quiet(false);
    println!("切 200 次、关 200 次、换主题 200 次做完");
    // 等 1 秒的延迟存盘落下来，再量。
    std::thread::sleep(Duration::from_secs(2));
    let end = measure(&mut s, tmp)?;
    println!(
        "结束：线程 {}，打开的文件 {}，内存 {} 字节（比开始多 {:.2} MB）",
        end.0,
        end.1,
        end.2,
        (end.2 - start.2) as f64 / 1048576.0
    );
    s.quit()?;
    ensure(end.0 == start.0, "线程数没回到开始的值")?;
    ensure(end.1 == start.1, "打开的文件数没回到开始的值")?;
    ensure(end.2 - start.2 <= 5 * 1024 * 1024, "内存比开始多了 5 MB 以上")
}

// ---- 数像素（E9） ----

/// 打出彩色像素有几个、落在哪一段色相、有没有第三种颜色、占窗口 0.5% 以上的底色有几种。只记数，不判过不过。
fn pixels_cmd(path: &Path) -> R {
    let dec = png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(path).map_err(|e| format!("{}：{e}", path.display()))?,
    ));
    let mut r = dec.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; r.output_buffer_size().ok_or("图太大")?];
    let info = r.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.bit_depth != png::BitDepth::Eight {
        return Err("只认 8 位的图".into());
    }
    let (w, h) = (info.width as usize, info.height as usize);
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        t => return Err(format!("不认识的颜色格式 {t:?}")),
    };
    let c = pixels::count(&pixels::Image { rgba: &rgba, w, h });
    println!("图 {w}×{h}，{} 个像素", w * h);
    println!("彩色像素 {}（松绿 {}，朱红 {}）", c.colored, c.green, c.red);
    match c.third_hue {
        Some(hue) => println!("第三种颜色：有，{} 个像素，最多的在色相 {hue}°–{}°", c.third, hue + 10),
        None => println!("第三种颜色：没有"),
    }
    println!("占窗口 0.5% 以上的底色 {} 种", c.big_colors);
    Ok(())
}

// ---- shot（F1）：真窗口上能出图；被别的窗口挡住时也能 ----

fn read_png(path: &Path) -> Result<(Vec<u8>, usize, usize), String> {
    let dec = png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(path).map_err(|e| format!("{}：{e}", path.display()))?,
    ));
    let mut r = dec.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; r.output_buffer_size().ok_or("图太大")?];
    let info = r.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err(format!("不是 8 位 RGBA：{:?} {:?}", info.color_type, info.bit_depth));
    }
    Ok((buf, info.width as usize, info.height as usize))
}

/// 让主程序存一张图，核对：尺寸是 1200×800 的整数倍；左上角是桌面色，正中是亮纸色；没有彩色。
/// 要证明的：存出来的图是窗口里真的画面，缩放对。所以起法要让画面确定：
/// `--no-builtin` 起（任务 16），默认排法是一块空分区、选中着，正中就是亮纸色，不受内置插件的排法影响。
/// `tag` 只用在文件名里，不能带空格（`shot` 命令按空白分参数）。
fn shot_and_verify(s: &mut Session, tmp: &Path, tag: &str) -> R {
    let t = theme_nums(s)?;
    let color = |k: &str| -> Result<[u8; 3], String> {
        let v = t.get(k).ok_or(format!("主题里没有 {k}"))?;
        let n = u32::from_str_radix(v.trim_start_matches('#'), 16).map_err(|e| e.to_string())?;
        Ok([(n >> 16) as u8, (n >> 8) as u8, n as u8])
    };
    let path = tmp.join(format!("{tag}-{}.png", std::process::id()));
    let _ = std::fs::remove_file(&path);
    s.cmd(&format!("shot {}", path.display()))?;
    let (px, w, h) = read_png(&path)?;
    let scale = w / 1200;
    println!("{tag}：{w}×{h}，缩放 {scale}");
    ensure(
        scale >= 1 && w == 1200 * scale && h == 800 * scale,
        format!("图的尺寸 {w}×{h} 不是 1200×800 的整数倍"),
    )?;
    let at = |x: usize, y: usize| {
        let i = (y * w + x) * 4;
        [px[i], px[i + 1], px[i + 2]]
    };
    // 四个角都在桌面那一圈缝里；正中和四分之一处都在分区的纸上。图存成半张、缩放不对，这几处会落错地方
    let (desk, sheet) = (color("desk")?, color("sheet-focus")?);
    let g = 2 * scale;
    for (x, y) in [(g, g), (w - 1 - g, g), (g, h - 1 - g), (w - 1 - g, h - 1 - g)] {
        ensure(at(x, y) == desk, format!("({x},{y}) 是 {:02X?}，不是桌面色", at(x, y)))?;
    }
    for (x, y) in [(w / 2, h / 2), (w / 4, h / 4), (3 * w / 4, 3 * h / 4)] {
        ensure(at(x, y) == sheet, format!("({x},{y}) 是 {:02X?}，不是亮纸色", at(x, y)))?;
    }
    println!("四个角是桌面色 {desk:02X?}，正中和四分之一处是亮纸色 {sheet:02X?}");
    let c = pixels::count(&pixels::Image { rgba: &px, w, h });
    println!("彩色像素 {}，第三种 {}，占 0.5% 以上的底色 {} 种", c.colored, c.third, c.big_colors);
    let _ = std::fs::remove_file(&path);
    ensure(c.colored == 0, "没有事的窗口里有彩色")
}

fn shot(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "shot");
    let mut s = Session::start(&exe(dist), &home, &["--no-builtin"], Duration::from_secs(60))?;
    s.ready()?;
    // 等窗口真的显示出来、收到尺寸事件
    std::thread::sleep(Duration::from_secs(1));
    shot_and_verify(&mut s, tmp, "shot")?;
    s.quit()
}

fn shot_covered(dist: &Path, tmp: &Path) -> R {
    let mut a = Session::start(&exe(dist), &fresh_home(tmp, "covered-a"), &["--no-builtin"], Duration::from_secs(60))?;
    // 这一项本来就要第一个窗口被挡住
    a.may_be_covered(true);
    a.ready()?;
    std::thread::sleep(Duration::from_secs(1));
    // 第二个主程序（另一个 FINYARD_HOME）开在同一块屏幕的同一个位置，盖住第一个。
    let mut b = Session::start(&exe(dist), &fresh_home(tmp, "covered-b"), &["--no-builtin"], Duration::from_secs(60))?;
    b.ready()?;
    std::thread::sleep(Duration::from_secs(1));
    let wins = cg::windows()?;
    let ia = wins.iter().position(|w| w.pid == a.pid()).ok_or("找不到第一个窗口（还在屏幕上吗）")?;
    let ib = wins.iter().position(|w| w.pid == b.pid()).ok_or("找不到第二个窗口")?;
    let (wa, wb) = (wins[ia], wins[ib]);
    println!("第一个窗口 {wa:?}（第 {ia} 层），第二个 {wb:?}（第 {ib} 层，0 是最前）");
    let (cx, cy) = (wa.x + wa.w / 2.0, wa.y + wa.h / 2.0);
    ensure(ib < ia, "第二个窗口不在第一个前面，这条检查没意义")?;
    ensure(
        cx >= wb.x && cx <= wb.x + wb.w && cy >= wb.y && cy <= wb.y + wb.h,
        "第二个窗口没盖住第一个的正中",
    )?;
    shot_and_verify(&mut a, tmp, "shotcovered")?;
    b.quit()?;
    a.quit()
}

/// E8 最后一行：PRESENTED 的条件。窗口隐藏时要求重画，不打 PRESENTED（尺寸是 0 那一步见下面）；
/// 正常时让一次绘制故意慢 50 毫秒，打点跟着晚 50 毫秒（和不慢的比，中位数差 40–80 毫秒）。
/// 界面文件夹用 dist 旁边的 `plugui/ok-label`（accept.sh 拷过去），load-ui 放进分区后会武装一次 PRESENTED。
fn presented(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "presented");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    std::thread::sleep(Duration::from_secs(1));
    let ui = dist.join("plugui/ok-label");
    let no_present = |s: &mut Session, what: &str| -> R {
        s.cmd("present on")?;
        let got = cmd_then_wait(s, "redraw", "PRESENTED", Duration::from_secs(1))?;
        s.cmd("present off")?;
        ensure(got.is_none(), format!("{what}时打了 PRESENTED"))
    };
    // 放进界面：正常情况下要打一次
    let got = cmd_then_wait(&mut s, &format!("load-ui 0 {}", ui.display()), "PRESENTED", Duration::from_secs(2))?;
    ensure(got.is_some(), "放进界面后没打 PRESENTED")?;
    // 隐藏：这一段是检查自己把窗口藏起来，系统报的「看不见」（OCCLUDED true）不算作废。显示出来半秒以后收回
    s.may_be_covered(true);
    s.cmd("window hide")?;
    std::thread::sleep(Duration::from_millis(300));
    no_present(&mut s, "窗口隐藏")?;
    s.cmd("window show")?;
    std::thread::sleep(Duration::from_millis(500));
    s.may_be_covered(false);
    // 尺寸是 0 那一步真窗口上做不了：`resize 0 0` 以后窗口还是 2400×1600，Slint 和 macOS 把窗口限在最小尺寸以上
    // （任务 16 后一半实测）。协调者定：真窗口上去掉这一步，离屏测试里有（窗口尺寸是 0 时不算画了这一帧）。
    // 正常和慢 50 毫秒各 7 次，比中位数
    let lag = |s: &mut Session, slow: u64| -> Result<f64, String> {
        let mut v = vec![];
        for _ in 0..7 {
            s.cmd("present on")?;
            s.cmd(&format!("slowdraw {slow}"))?;
            let r = s.cmd("redraw")?;
            let t0: f64 = r
                .iter()
                .find_map(|l| l.strip_prefix("REDRAW "))
                .and_then(|v| v.trim().parse().ok())
                .ok_or("redraw 没回 REDRAW")?;
            let p = match r.iter().find(|l| l.starts_with("PRESENTED")) {
                Some(l) => l.clone(),
                None => s.wait_for("PRESENTED", Duration::from_secs(2))?.ok_or("正常窗口要求重画后没打 PRESENTED")?,
            };
            let t1: f64 = p.split_whitespace().nth(1).and_then(|v| v.parse().ok()).ok_or("PRESENTED 行读不懂")?;
            v.push(t1 - t0);
            std::thread::sleep(Duration::from_millis(100));
        }
        v.sort_by(f64::total_cmp);
        println!("slowdraw {slow}：要求重画到 PRESENTED {v:?} 毫秒");
        Ok(v[3])
    };
    let base = lag(&mut s, 0)?;
    let slow = lag(&mut s, 50)?;
    println!("中位数：正常 {base:.1}，慢 50 毫秒 {slow:.1}，差 {:.1}", slow - base);
    ensure(
        (40.0..=80.0).contains(&(slow - base)),
        format!("慢 50 毫秒的那次打点晚了 {:.1} 毫秒，不在 40–80 里", slow - base),
    )?;
    s.quit()
}

/// 发一条命令，再等以 `prefix` 开头的一行。这一行可能在命令回 `OK` 之前就到了，混在回答里，那样也算（任务 16 后一半：
/// 真窗口上一帧现在来得快，`load-ui` 的 `PRESENTED` 常常在 `OK` 之前）。
fn cmd_then_wait(s: &mut Session, c: &str, prefix: &str, wait: Duration) -> Result<Option<String>, String> {
    if let Some(l) = s.cmd(c)?.into_iter().find(|l| l.starts_with(prefix)) {
        return Ok(Some(l));
    }
    s.wait_for(prefix, wait)
}

// ---- 任务 12：核心接到界面上 ----

/// 把 testkit 装成用户插件：`<home>/plugins/<dir>/`。accept.sh 把 testkit 和界面文件放在 dist/testkit/ 下。
fn install(dist: &Path, home: &Path, dir: &str, id: &str, args: &[&str], ui: &str) -> R {
    let d = home.join("plugins").join(dir);
    std::fs::create_dir_all(d.join("bin")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(d.join("ui")).map_err(|e| e.to_string())?;
    std::fs::copy(dist.join("testkit/testkit"), d.join("bin/testkit")).map_err(|e| format!("拷 testkit：{e}"))?;
    std::fs::copy(dist.join("testkit/testui").join(ui), d.join("ui/main.slint")).map_err(|e| format!("拷 {ui}：{e}"))?;
    let a: Vec<String> = args.iter().map(|s| format!("{s:?}")).collect();
    std::fs::write(
        d.join("plugin.toml"),
        format!(
            "id = \"{id}\"\nname = \"{dir}\"\nversion = \"0\"\nprotocol = 1\n[process]\nexec = \"bin/testkit\"\nargs = [{}]\n[ui]\nfile = \"ui/main.slint\"\n",
            a.join(", ")
        ),
    )
    .map_err(|e| e.to_string())
}

/// 等这个插件的下一个 PRESENTED，返回 (时刻, 视图)。
fn presented_of(s: &mut Session, id: &str, wait: Duration) -> Result<(f64, u64), String> {
    let end = Instant::now() + wait;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let l = s
            .wait_for("PRESENTED ", left)?
            .ok_or(format!("{} ms 内 {id} 没有 PRESENTED", wait.as_millis()))?;
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.get(4) == Some(&id) {
            let t = w[1].parse::<f64>().map_err(|e| e.to_string())?;
            let view = w[2].strip_prefix("view=").and_then(|v| v.parse().ok()).ok_or("PRESENTED 行读不懂")?;
            return Ok((t, view));
        }
    }
}

fn status_of(s: &mut Session, id: &str) -> Result<Vec<String>, String> {
    let lines = s.cmd("status")?;
    let l = lines
        .iter()
        .find(|l| l.split_whitespace().nth(1) == Some(id))
        .ok_or(format!("status 里没有 {id}"))?;
    Ok(l.split_whitespace().map(str::to_string).collect())
}

fn pid_of(s: &mut Session, id: &str) -> Result<i32, String> {
    status_of(s, id)?
        .iter()
        .find_map(|w| w.strip_prefix("pid="))
        .and_then(|p| p.parse().ok())
        .ok_or(format!("{id} 没有进程号"))
}

fn signal(pid: i32, sig: i32) -> R {
    // SAFETY: 只是发信号。进程号刚从 status 拿到，是这次起的插件。
    ensure(unsafe { libc::kill(pid, sig) } == 0, format!("给 {pid} 发信号 {sig} 失败"))
}

/// ticker 的序号：同一个视图里一个接一个，不跳号。
fn ticker_ok(s: &Session) -> R {
    let v = s.set_values("test.ticker", "seq");
    for w in v.windows(2) {
        if w[0].0 == w[1].0 {
            ensure(w[1].1 == w[0].1 + 1 || w[1].1 == 0, format!("ticker 跳号：{} 之后是 {}", w[0].1, w[1].1))?;
        }
    }
    println!("ticker 应用了 {} 个序号，连续", v.len());
    ensure(!v.is_empty(), "ticker 一个序号都没应用")
}

/// 带 ticker 和 form 起一个主程序，ticker 放在分区 0。
fn with_ticker(dist: &Path, tmp: &Path, name: &str) -> Result<(Session, PathBuf), String> {
    let home = fresh_home(tmp, name);
    install(dist, &home, "ticker", "test.ticker", &["ticker"], "ticker.slint")?;
    install(dist, &home, "form", "test.form", &["form"], "form.slint")?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    s.wait_for("SCAN ", Duration::from_secs(3))?.ok_or("3 秒内没扫插件目录")?;
    s.cmd("enable test.ticker")?;
    s.cmd("pick 0 test.ticker")?;
    presented_of(&mut s, "test.ticker", Duration::from_secs(5))?;
    s.cmd("split 0 lr")?;
    Ok((s, home))
}

/// F2「点启用到界面出现」：enable 命令 → PRESENTED ≤ 1 秒；ticker 不跳号；TICK 最大间隔 ≤ 50 毫秒。
fn wenable(dist: &Path, tmp: &Path) -> R {
    let (mut s, _) = with_ticker(dist, tmp, "wenable")?;
    let mark = s.tick_mark();
    let t0 = mono_ms();
    s.cmd("enable test.form")?;
    s.cmd("pick 1 test.form")?;
    let (t1, view) = presented_of(&mut s, "test.form", Duration::from_secs(3))?;
    std::thread::sleep(Duration::from_millis(500));
    let gap = s.tick_max_gap(mark)?;
    println!("enable → PRESENTED（视图 {view}）{:.1} ms，线 1000；TICK 最大间隔 {gap:.1} ms，线 50", t1 - t0);
    ticker_ok(&s)?;
    s.quit()?;
    ensure(t1 - t0 <= 1000.0, "启用到界面出现超过 1 秒")?;
    ensure(gap <= 50.0, "TICK 最大间隔超过 50 毫秒")
}

/// F2「杀掉一个插件」：示例插件（任务 15 起用真的）开两个视图；60 秒内 kill -9 三次。前两次 3 秒内两个视图都 PRESENTED；第 3 次后出错，10 秒内没有新进程。
fn wkill(dist: &Path, tmp: &Path) -> R {
    let (mut s, _) = with_ticker(dist, tmp, "wkill")?;
    s.cmd(&format!("pick 1 {EXAMPLE}"))?;
    presented_of(&mut s, EXAMPLE, Duration::from_secs(3))?;
    s.cmd("split 1 tb")?;
    s.cmd(&format!("pick 2 {EXAMPLE}"))?;
    presented_of(&mut s, EXAMPLE, Duration::from_secs(3))?;
    for round in 1..=3 {
        let pid = pid_of(&mut s, EXAMPLE)?;
        let t0 = mono_ms();
        signal(pid, libc::SIGKILL)?;
        println!("第 {round} 次 kill -9 {pid}");
        if round < 3 {
            let a = presented_of(&mut s, EXAMPLE, Duration::from_secs(4))?;
            let b = presented_of(&mut s, EXAMPLE, Duration::from_secs(4))?;
            let ms = a.0.max(b.0) - t0;
            println!("两个视图（{}、{}）都 PRESENTED：{ms:.1} ms，线 3000", a.1, b.1);
            ensure(ms <= 3000.0, format!("第 {round} 次恢复超过 3 秒"))?;
        }
    }
    std::thread::sleep(Duration::from_secs(2));
    let st = status_of(&mut s, EXAMPLE)?;
    println!("第 3 次后：{}", st.join(" "));
    ensure(st.get(2).map(String::as_str) == Some("error"), "第 3 次后不是出错")?;
    let before = st.iter().find(|w| w.starts_with("gen=")).cloned();
    std::thread::sleep(Duration::from_secs(10));
    let after = status_of(&mut s, EXAMPLE)?.into_iter().find(|w| w.starts_with("gen="));
    ensure(before == after, "出错以后 10 秒内又起了新的一代")?;
    ticker_ok(&s)?;
    s.quit()
}

/// F4「正常退出和崩溃」的后一半，用真主程序（任务 23，C3）：发行版、测试入口下发 `panic`。主线程 panic，
/// `panic = "abort"` 让主程序立刻死掉（SIGABRT）；看门进程 3 秒内收掉插件（ticker、示例插件），`watcher.log` 有一行。
fn panic_release(dist: &Path, tmp: &Path) -> R {
    let (mut s, home) = with_ticker(dist, tmp, "panic")?;
    s.cmd(&format!("pick 1 {EXAMPLE}"))?;
    presented_of(&mut s, EXAMPLE, Duration::from_secs(3))?;
    let pids = [pid_of(&mut s, "test.ticker")?, pid_of(&mut s, EXAMPLE)?];
    let t0 = mono_ms();
    let st = s.send_and_wait_death("panic", Duration::from_secs(3))?;
    use std::os::unix::process::ExitStatusExt;
    println!("panic 以后主程序：{st:?}");
    ensure(st.and_then(|s| s.signal()) == Some(libc::SIGABRT), "主程序 3 秒内没有 abort 掉")?;
    // 只问不发信号：插件进程是这次起的，3 秒内要都没了
    let alive = |p: i32| unsafe { libc::kill(p, 0) } == 0;
    while mono_ms() - t0 < 3000.0 && pids.iter().any(|&p| alive(p)) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let left: Vec<i32> = pids.iter().copied().filter(|&p| alive(p)).collect();
    println!("panic 到插件 {pids:?} 都没了：{:.1} ms，还在的 {left:?}，线 3000", mono_ms() - t0);
    ensure(left.is_empty(), "3 秒内看门进程没收掉插件")?;
    let log = std::fs::read_to_string(home.join("logs/watcher.log")).unwrap_or_default();
    let line = log.lines().find(|l| l.contains("主程序没了"));
    println!("watcher.log：{line:?}");
    ensure(line.is_some(), "watcher.log 里没有记录")
}

/// 点窗口的关闭按钮（测试命令 `closewin` 给窗口发关闭请求，和人点走同一条路）：主程序正常退出，
/// 3 秒内主程序和插件进程都没了，`host.log` 最后一行是「正常退出」，接着能再开。
/// 改前窗口只是藏起来，主程序、插件都还在，再开一个说「已经有一个 finyard 在用」。
fn wclose(dist: &Path, tmp: &Path) -> R {
    let (mut s, home) = with_ticker(dist, tmp, "wclose")?;
    let pid = pid_of(&mut s, "test.ticker")?;
    let t0 = mono_ms();
    let st = s.send_and_wait_death("closewin", Duration::from_secs(3))?;
    println!("关窗口以后主程序：{st:?}，{:.1} ms", mono_ms() - t0);
    ensure(st.is_some_and(|s| s.success()), "关了窗口 3 秒，主程序没有正常退出")?;
    ensure(unsafe { libc::kill(pid, 0) } != 0, "主程序退了，插件进程还在")?;
    let log = std::fs::read_to_string(home.join("logs/host.log")).unwrap_or_default();
    println!("host.log 最后一行：{:?}", log.lines().last());
    ensure(log.trim_end().ends_with("正常退出"), "host.log 最后一行不是「正常退出」")?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(60))?;
    s.ready()?;
    s.quit()
}

/// F2「插件卡住」：SIGSTOP 示例插件（任务 15 起用真的） ≤ 5 秒到没响应；TICK ≤ 50 毫秒；ticker 不跳号；SIGCONT 后回到在跑、同一代、实例没重造。
fn whang(dist: &Path, tmp: &Path) -> R {
    let (mut s, _) = with_ticker(dist, tmp, "whang")?;
    s.cmd(&format!("pick 1 {EXAMPLE}"))?;
    presented_of(&mut s, EXAMPLE, Duration::from_secs(3))?;
    let gen0 = status_of(&mut s, EXAMPLE)?.into_iter().find(|w| w.starts_with("gen="));
    let pid = pid_of(&mut s, EXAMPLE)?;
    let mark = s.tick_mark();
    let t0 = mono_ms();
    signal(pid, libc::SIGSTOP)?;
    let mut hung = None;
    while mono_ms() - t0 < 6000.0 {
        if let Some(l) = s.wait_for("PLUGIN_STATE ", Duration::from_millis(500))?
            && l.contains(&format!("{EXAMPLE} unresponsive"))
        {
            hung = Some(l.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) - t0);
            break;
        }
    }
    let gap = s.tick_max_gap(mark)?;
    signal(pid, libc::SIGCONT)?;
    let hung = hung.ok_or("6 秒内没到没响应")?;
    println!("SIGSTOP → 没响应 {hung:.1} ms，线 5000；TICK 最大间隔 {gap:.1} ms");
    s.wait_for("PLUGIN_STATE ", Duration::from_secs(3))?.ok_or("SIGCONT 后 3 秒没回到在跑")?;
    let after = status_of(&mut s, EXAMPLE)?;
    ensure(after.get(2).map(String::as_str) == Some("running"), "SIGCONT 后不是在跑")?;
    ensure(after.iter().find(|w| w.starts_with("gen=")) == gen0.as_ref(), "SIGCONT 后换了一代")?;
    ticker_ok(&s)?;
    s.quit()?;
    ensure(hung <= 5000.0, "到没响应超过 5 秒")?;
    ensure(gap <= 50.0, "TICK 最大间隔超过 50 毫秒")
}

/// F3「选中跟随点击」：三块各放一个 form，点按钮、输入框、空白处、滚动条，选中依次变成被点的那块；按钮的回调恰好一次；INSTANCE_NEW 不增加。
fn clickfollow(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "clickfollow");
    install(dist, &home, "form", "test.form", &["form"], "form.slint")?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    s.wait_for("SCAN ", Duration::from_secs(3))?.ok_or("3 秒内没扫插件目录")?;
    s.cmd("enable test.form")?;
    s.cmd("split 0 lr")?;
    s.cmd("split 1 tb")?;
    for p in 0..3 {
        s.cmd(&format!("pick {p} test.form"))?;
        presented_of(&mut s, "test.form", Duration::from_secs(3))?;
    }
    let (rects, _) = panes(&mut s)?;
    let mut news = 0;
    // 分区里的几处（相对分区左上角）：标题栏 32，内容区缩进 4；form 从上往下是标题（12–36）、
    // 输入框（44–76）、按钮那一行（84–112）、列表（120 起），列表的滚动条贴着右边
    for (p, r) in &rects {
        for (what, dx, dy) in [
            ("输入框", 60.0, 92.0),
            ("按钮", 40.0, 130.0),
            ("空白处", r[2] - 40.0, 130.0),
            ("滚动条", r[2] - 18.0, 232.0),
        ] {
            s.cmd(&format!("clickxy {} {}", r[0] + dx, r[1] + dy))?;
            let f = focused(&mut s)?;
            println!("点分区 {p} 的{what}：选中 {f}");
            ensure(f == *p, format!("点分区 {p} 的{what}后选中的是 {f}"))?;
        }
        // 回调要走一个来回（主程序 → 插件 → 设属性），点完马上读常常还是空的（任务 16 后一半实测）：等到有回答，再隔 300 毫秒看还是 1 次
        wait_prop(&mut s, *p, "got", 2000, |v| v.contains("n="))?;
        std::thread::sleep(Duration::from_millis(300));
        let got = prop(&mut s, *p, "got")?;
        println!("分区 {p} 的按钮回调：{got}");
        ensure(got.contains("n=1\""), format!("分区 {p} 的按钮回调不是恰好一次"))?;
        while let Some(l) = s.wait_for("INSTANCE_NEW ", Duration::from_millis(50))? {
            news += 1;
            println!("多造了实例：{l}");
        }
    }
    s.quit()?;
    ensure(news == 0, format!("点击期间造了 {news} 个实例"))
}

/// 主程序内存，带插件管理、两套主题（内置，默认排法放在分区 0）和示例插件（内置，放在分区 1），第 15 秒。
/// 线照 F2 的 110 MB；插件管理和示例插件进程各自 ≤ 5 MB。任务 15 起用真的示例插件，不再用 ticker、form 顶着。
fn memplug(dist: &Path, tmp: &Path) -> R {
    let mut worst = 0u64;
    let mut worst_plug = 0u64;
    for i in 1..=3 {
        let t0 = mono_ms();
        let home = fresh_home(tmp, &format!("memplug{i}"));
        let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
        s.ready()?;
        presented_of(&mut s, "finyard.manager", Duration::from_secs(5))?;
        s.cmd("split 0 lr")?;
        s.cmd(&format!("pick 1 {EXAMPLE}"))?;
        presented_of(&mut s, EXAMPLE, Duration::from_secs(5))?;
        let left = 15_000.0 - (mono_ms() - t0);
        ensure(left > 0.0, "到两个插件都 PRESENTED 已经超过 15 秒")?;
        std::thread::sleep(Duration::from_millis(left as u64));
        let fp = cg::footprint(s.pid()).ok_or("查不到 ri_phys_footprint")?;
        println!(
            "第 {i} 次：第 {:.1} 秒 主程序 {fp} 字节 = {:.1} MB",
            (mono_ms() - t0) / 1e3,
            fp as f64 / 1048576.0
        );
        for id in ["finyard.manager", EXAMPLE] {
            let pid = pid_of(&mut s, id)?;
            let p = cg::footprint(pid).ok_or("查不到插件的 ri_phys_footprint")?;
            println!("  {id} {p} 字节 = {:.2} MB", p as f64 / 1048576.0);
            worst_plug = worst_plug.max(p);
        }
        worst = worst.max(fp);
        s.quit()?;
    }
    let line = 110 * 1024 * 1024;
    println!("最大 {worst} 字节，线 {line} 字节；插件进程最大 {worst_plug} 字节，线 5 MB");
    ensure(worst <= line, "主程序超过 110 MB")?;
    ensure(worst_plug <= 5 * 1024 * 1024, "插件进程超过 5 MB")
}

/// 任务 15：示例插件在真窗口上用键盘打字、点「打个招呼」、看到问候和通知条、滚列表。
/// 点的位置照 plugins/example/ui/main.slint 的排法算：内容区里留白 12，「名字」16 高、隔 4，输入框 32 高；按钮在输入框右边。
/// 位置对不对、画出来对不对，要开窗口看。
fn wexample(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "wexample");
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    presented_of(&mut s, "finyard.manager", Duration::from_secs(5))?;
    s.cmd("split 0 lr")?;
    s.cmd(&format!("pick 1 {EXAMPLE}"))?;
    presented_of(&mut s, EXAMPLE, Duration::from_secs(5))?;
    let (r, _) = panes(&mut s)?;
    let p = r.iter().find(|r| r.0 == 1).ok_or("没有分区 1")?.1;
    let (cx, cy, cw) = (p[0] + 4.0, p[1] + 32.0, p[2] - 8.0);
    let field_y = cy + 12.0 + 16.0 + 4.0 + 16.0;
    // 点输入框，用键盘打字，回车
    s.cmd(&format!("clickxy {} {field_y}", cx + 60.0))?;
    s.cmd("type 键盘")?;
    s.cmd("key enter")?;
    let g = wait_prop(&mut s, 1, "greeting", 2000, |v| v.contains("你好，键盘。"))?;
    println!("打字、回车：问候 {g}");
    // 点「打个招呼」（约 88 宽，贴着右边留白 12）
    s.cmd(&format!("clickxy {} {field_y}", cx + cw - 12.0 - 44.0))?;
    let a = s.wait_for("NOTICE_SHOW ", Duration::from_secs(2))?.ok_or("点按钮没有通知条")?;
    println!("点「打个招呼」：{a}");
    ensure(a.contains("from=示例插件") && a.contains("打过招呼了"), "通知条不对")?;
    let n = s.cmd("notices")?;
    println!("通知条：{n:?}");
    // 滚列表（列表在问候、动静条、组名下面）
    let list_y = cy + 12.0 + 52.0 + 8.0 + 24.0 + 8.0 + 24.0 + 8.0 + 28.0 + 8.0 + 100.0;
    // 一行约 28 像素，1000 行约 28000：原来滚 14000 只到第 500 行上下（任务 16 后一半看图发现），滚 60000 一定到底
    // 一下滚很远时 ListView 按估出来的总高度停，可能差最后一行；隔 300 毫秒再补滚一下，和离屏的 scroll_to 一样
    s.cmd(&format!("scroll {} {list_y} -60000", cx + cw / 2.0))?;
    std::thread::sleep(Duration::from_millis(300));
    s.cmd(&format!("scroll {} {list_y} -2000", cx + cw / 2.0))?;
    std::thread::sleep(Duration::from_millis(300));
    let shot = tmp.join("wexample.png");
    s.cmd(&format!("shot {}", shot.display()))?;
    println!("滚到底以后存了一张图：{}（列表滚到哪要看图）", shot.display());
    if let Some(d) = std::env::var_os("FINYARD_PROBE_KEEP") {
        let _ = std::fs::copy(&shot, Path::new(&d).join("wexample-scrolled.png"));
    }
    let _ = std::fs::remove_file(&shot);
    // 任务 16：输入框跟着光标滚。清空输入框，打 200 个字母，光标还要画在输入框露出来的那一段里。
    // 输入框：内容区留白 12，宽到「打个招呼」左边（按钮约 88 宽、隔 8）；高 32。光标在闪，存几张图比：只有光标那几列会变
    let field = (cx + 12.0, field_y - 16.0, cw - 24.0 - 88.0 - 8.0, 32.0);
    s.cmd(&format!("clickxy {} {field_y}", cx + 60.0))?;
    // 里面是刚才的「键盘」两个字，光标落在结尾：退 5 下清空
    for _ in 0..5 {
        s.cmd("key backspace")?;
    }
    s.cmd(&format!("type {}", "a".repeat(200)))?;
    println!("清空输入框，打了 200 个字母");
    cursor_visible(&mut s, tmp, field)?;
    // 一次打进 3000 个汉字（一条 type 命令，中间不画）：主程序还活着，字没超过上限（太长不收），还能画、还能答命令
    s.cmd(&format!("type {}", "汉".repeat(3000)))?;
    std::thread::sleep(Duration::from_millis(500));
    let p2 = tmp.join("wexample-long.png");
    s.cmd(&format!("shot {}", p2.display()))?;
    let _ = std::fs::remove_file(&p2);
    let st = status_of(&mut s, EXAMPLE)?;
    println!("一次打进 3000 个汉字以后：主程序还在答命令，示例插件 {}", st.join(" "));
    ensure(st.get(2).map(String::as_str) == Some("running"), "示例插件不在跑了")?;
    s.quit()
}

/// 光标画在 `field`（逻辑像素 x, y, w, h）露出来的那一段里：隔 250 毫秒存图，最多 8 张，
/// 输入框里有像素变了（光标一闪一灭），变的那几列窄（不超过 3 个逻辑像素宽），而且都在框里。
fn cursor_visible(s: &mut Session, tmp: &Path, field: (f32, f32, f32, f32)) -> R {
    let path = tmp.join(format!("cursor-{}.png", std::process::id()));
    let mut first: Option<(Vec<u8>, usize, usize)> = None;
    for k in 0..8 {
        let _ = std::fs::remove_file(&path);
        s.cmd(&format!("shot {}", path.display()))?;
        let img = read_png(&path)?;
        let _ = std::fs::remove_file(&path);
        let Some((a, w, h)) = &first else {
            first = Some(img);
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let (b, w2, h2) = &img;
        ensure(w == w2 && h == h2, "两张图大小不一样")?;
        let scale = (*w / 1200) as f32;
        let (x0, y0) = ((field.0 * scale) as usize, (field.1 * scale) as usize);
        let (x1, y1) = (((field.0 + field.2) * scale) as usize, ((field.1 + field.3) * scale) as usize);
        let mut cols = std::collections::BTreeSet::new();
        let mut outside = 0usize;
        for y in 0..*h {
            for x in 0..*w {
                let i = (y * w + x) * 4;
                if a[i..i + 3] != b[i..i + 3] {
                    if x >= x0 && x < x1 && y >= y0 && y < y1 {
                        cols.insert(x);
                    } else {
                        outside += 1;
                    }
                }
            }
        }
        if let (Some(l), Some(r)) = (cols.first(), cols.last()) {
            let (l, r) = (*l as f32 / scale, *r as f32 / scale);
            println!(
                "第 {k} 张和第 0 张比：输入框里变了的列从 x={l:.1} 到 {r:.1}（框 {:.1}–{:.1}）；框外变了 {outside} 个像素（动静条之类）",
                field.0,
                field.0 + field.2
            );
            ensure(r - l <= 3.0, "输入框里变了的地方比光标宽，不是光标在闪")?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("2 秒里输入框里一个像素都没变：光标没画在露出来的那一段里".into())
}

// ---- 任务 13：确认框、通知条在真窗口上的键盘和鼠标 ----

/// 分区里插件的一个属性（`get`），取 JSON 原文。
fn prop(s: &mut Session, pane: u64, name: &str) -> Result<String, String> {
    s.cmd(&format!("get {pane} {name}"))?
        .iter()
        .find_map(|l| l.strip_prefix(&format!("GET {pane} {name} ")).map(str::to_string))
        .ok_or(format!("get {pane} {name} 没有回答"))
}

fn confirm_open(s: &mut Session, pane: u64) -> Result<bool, String> {
    Ok(s.cmd(&format!("confirm {pane}"))?.iter().any(|l| l.contains("open=true")))
}

/// 等某个属性满足条件，最多 `ms` 毫秒。
fn wait_prop(s: &mut Session, pane: u64, name: &str, ms: u64, ok: impl Fn(&str) -> bool) -> Result<String, String> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let v = prop(s, pane, name)?;
        if ok(&v) {
            return Ok(v);
        }
        if Instant::now() >= end {
            return Err(format!("{ms} ms 内 {name} 没等到，现在是 {v}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 确认框：asker 在分区 0、form 在分区 1。按键走 winit 以外的同一条派发路（测试命令），要开窗口看的是真窗口里焦点和画面对不对。
/// 打开时焦点给确认框；Tab 转、回车答当前的；Esc 答 cancel；这期间打字插件收不到；点另一块能打字；点回遮罩回车有效；关掉后焦点回插件。
fn wconfirm(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "wconfirm");
    install(dist, &home, "asker", "test.asker", &["asker"], "asker.slint")?;
    install(dist, &home, "form", "test.form", &["form"], "form.slint")?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    s.wait_for("SCAN ", Duration::from_secs(3))?.ok_or("3 秒内没扫插件目录")?;
    s.cmd("enable test.asker")?;
    s.cmd("pick 0 test.asker")?;
    presented_of(&mut s, "test.asker", Duration::from_secs(5))?;
    s.cmd("split 0 lr")?;
    s.cmd("enable test.form")?;
    s.cmd("pick 1 test.form")?;
    presented_of(&mut s, "test.form", Duration::from_secs(5))?;
    let (rects, _) = panes(&mut s)?;
    let r0 = rects.iter().find(|r| r.0 == 0).ok_or("没有分区 0")?.1;
    let r1 = rects.iter().find(|r| r.0 == 1).ok_or("没有分区 1")?.1;
    // asker 的输入框在内容区里 44–76（标题栏 32、内容区缩进 4）
    s.cmd(&format!("clickxy {} {}", r0[0] + 60.0, r0[1] + 32.0 + 60.0))?;
    s.cmd("type ab")?;
    wait_prop(&mut s, 0, "echo", 2000, |v| v.ends_with(":ab\""))?;
    s.cmd("invoke 0 ask plain")?;
    std::thread::sleep(Duration::from_millis(300));
    ensure(confirm_open(&mut s, 0)?, "确认框没开")?;
    s.cmd("type zz")?;
    s.cmd("key tab")?;
    s.cmd("key enter")?;
    let last = wait_prop(&mut s, 0, "last", 2000, |v| v.contains("a="))?;
    println!("Tab、回车：{last}");
    ensure(last.contains("a=1"), "Tab 后回车答的不是第 1 个")?;
    ensure(prop(&mut s, 0, "echo")?.ends_with(":ab\""), "确认框开着时插件收到了打字")?;
    s.cmd("type c")?;
    wait_prop(&mut s, 0, "echo", 2000, |v| v.ends_with(":abc\""))?;
    println!("关掉后接着打字进了插件的输入框");
    s.cmd("invoke 0 ask danger")?;
    std::thread::sleep(Duration::from_millis(300));
    s.cmd("key esc")?;
    // 危险是第 0 个、cancel 是第 1 个：Esc 答 1。上一个也答的 1，看 req 变没变
    let before = last.clone();
    let last = wait_prop(&mut s, 0, "last", 2000, |v| v != before && v.contains("a=1"))?;
    println!("危险 + Esc：{last}");
    s.cmd("invoke 0 ask nocancel")?;
    std::thread::sleep(Duration::from_millis(300));
    s.cmd("key esc")?;
    std::thread::sleep(Duration::from_millis(300));
    ensure(confirm_open(&mut s, 0)?, "没给 cancel，Esc 却把框关了")?;
    // 点另一块的输入框、打字；再点回遮罩、回车
    s.cmd(&format!("clickxy {} {}", r1[0] + 60.0, r1[1] + 32.0 + 60.0))?;
    s.cmd("type q")?;
    wait_prop(&mut s, 1, "echo", 2000, |v| v.ends_with(":q\""))?;
    s.cmd(&format!("clickxy {} {}", r0[0] + 14.0, r0[1] + 42.0))?;
    s.cmd("key enter")?;
    let last = wait_prop(&mut s, 0, "last", 2000, |v| v.contains("a=0"))?;
    println!("点另一块打字、再点回遮罩回车：{last}");
    s.quit()
}

/// 测试命令 `notices` 回的通知条，一条一行。回答里会混进同时到的别的行（NOTICE_SHOW、SLICE），只留 `NOTICE ` 开头的（任务 16 后一半）。
fn notices(s: &mut Session) -> Result<Vec<String>, String> {
    Ok(s.cmd("notices")?.into_iter().filter(|l| l.starts_with("NOTICE ")).collect())
}

/// 通知条：info 4 秒、warn 8 秒自己消失（看 NOTICE_SHOW、NOTICE_GONE 的时刻）；error 要点关闭；最多显示 3 条。
fn wnotice(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "wnotice");
    install(dist, &home, "asker", "test.asker", &["asker"], "asker.slint")?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    s.wait_for("SCAN ", Duration::from_secs(3))?.ok_or("3 秒内没扫插件目录")?;
    s.cmd("enable test.asker")?;
    s.cmd("pick 0 test.asker")?;
    presented_of(&mut s, "test.asker", Duration::from_secs(5))?;
    for (level, secs) in [("info", 4000.0), ("warn", 8000.0)] {
        s.cmd(&format!("invoke 0 note {level}"))?;
        let a = s.wait_for("NOTICE_SHOW ", Duration::from_secs(2))?.ok_or("通知条没出来")?;
        let b = s.wait_for("NOTICE_GONE ", Duration::from_secs(10))?.ok_or("通知条没自己消失")?;
        let t = |l: &str| l.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        let d = t(&b) - t(&a);
        println!("{level}：{d:.1} ms 后消失，要 {secs} ms");
        ensure((d - secs).abs() <= 300.0, format!("{level} 显示了 {d:.1} ms"))?;
    }
    s.cmd("invoke 0 note error4")?;
    std::thread::sleep(Duration::from_millis(500));
    let n = notices(&mut s)?;
    let shown = n.iter().filter(|l| l.contains("shown=true")).count();
    ensure(n.len() == 4 && shown == 3, format!("4 条 error：{n:?}"))?;
    std::thread::sleep(Duration::from_secs(10));
    ensure(notices(&mut s)?.len() == 4, "error 10 秒后自己没了")?;
    // 点第一条的关闭：窗口 1200×800，通知条宽 320，右边留 16、下边留 16；一行正文的通知条高 62，三条之间隔 8
    let (x, top) = (1200.0 - 16.0 - 320.0, 800.0 - 16.0 - 62.0 * 3.0 - 8.0 * 2.0);
    s.cmd(&format!("clickxy {} {}", x + 320.0 - 21.0, top + 21.0))?;
    std::thread::sleep(Duration::from_millis(300));
    let n = notices(&mut s)?;
    println!("点了第一条的关闭：{n:?}");
    ensure(n.len() == 3, "点关闭没关掉（位置是照排法算的，要开窗口确认）")?;
    s.quit()
}

// ---- 任务 14：插件管理在真窗口上点开关、答确认框、换主题 ----

/// 插件管理（默认排法放在分区 0）列表里第几行：看它界面上的 `rows`。
fn mgr_row(s: &mut Session, key: &str) -> Result<(usize, String), String> {
    let v: Vec<serde_json::Value> = serde_json::from_str(&prop(s, 0, "rows")?).map_err(|e| e.to_string())?;
    v.iter()
        .position(|r| r["key"] == key)
        .map(|i| (i, v[i].to_string()))
        .ok_or(format!("插件管理的列表里没有 {key}"))
}

/// 插件管理的排法（manager/ui/main.slint）：列表在内容区里 x=4、y=62+8，宽 min(372, (内容区宽-16)/2)，一行 52；
/// 开关在行的右边、竖着居中，宽 40；按钮右边留 8。内容区是分区缩 (4, 32, 4, 4)。
fn mgr_point(s: &mut Session, row: usize, what: &str) -> Result<(f32, f32), String> {
    let (r, _) = panes(s)?;
    let p = r.iter().find(|r| r.0 == 0).ok_or("没有分区 0")?.1;
    let (cx, cy, cw) = (p[0] + 4.0, p[1] + 32.0, p[2] - 8.0);
    let lw = 372.0f32.min((cw - 16.0) / 2.0);
    let (x0, y0) = (cx + 4.0, cy + 70.0 + 52.0 * row as f32);
    Ok(match what {
        "switch" => (x0 + lw - 8.0 - 20.0, y0 + 26.0),
        // 「用这套」约 65 宽
        _ => (x0 + lw - 8.0 - 32.0, y0 + 26.0),
    })
}

/// 放进一个插件，点它的开关，确认框开出来，回车答启用，到在跑；点深色的「用这套」，整窗换成深色。
/// 点的位置是照排法算的，要开窗口才知道对不对。
fn wmanager(dist: &Path, tmp: &Path) -> R {
    let home = fresh_home(tmp, "wmanager");
    install(dist, &home, "form", "test.form", &["form"], "form.slint")?;
    let mut s = Session::start(&exe(dist), &home, &[], Duration::from_secs(120))?;
    s.ready()?;
    presented_of(&mut s, "finyard.manager", Duration::from_secs(5))?;
    std::thread::sleep(Duration::from_millis(500));
    let (i, r) = mgr_row(&mut s, "u/form")?;
    println!("第 {i} 行：{r}");
    let (x, y) = mgr_point(&mut s, i, "switch")?;
    s.cmd(&format!("clickxy {x} {y}"))?;
    std::thread::sleep(Duration::from_millis(500));
    ensure(confirm_open(&mut s, 0)?, "点开关没开出确认框")?;
    s.cmd("key enter")?;
    let end = Instant::now() + Duration::from_secs(5);
    while status_of(&mut s, "test.form")?.get(2).map(String::as_str) != Some("running") {
        ensure(Instant::now() < end, "答启用后 5 秒没到在跑")?;
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("点开关、回车答启用：到在跑");
    let (i, _) = mgr_row(&mut s, "b/dark")?;
    let (x, y) = mgr_point(&mut s, i, "button")?;
    s.cmd(&format!("clickxy {x} {y}"))?;
    std::thread::sleep(Duration::from_millis(800));
    let t = s.cmd("theme")?;
    println!("点「用这套」以后：{t:?}");
    ensure(t.iter().any(|l| l.starts_with("THEME finyard.dark ")), "没换成深色")?;
    s.quit()
}

// ---- 任务 16：测试窗口开到最前面、不抢焦点；被挡住算作废；连开 1 小时 ----

fn overlaps(a: &cg::Win, b: &cg::Win) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// 测试窗口开到测试屏（`FINYARD_ACCEPT_SCREEN`，默认内建屏）的最前面，不抢键盘焦点。
/// 先起一个挡人的窗口（另一个 finyard 测试窗口，不带内置插件）占着那个位置，再连起 5 次测试窗口。每次：
/// 系统的窗口列表里（从前到后），它排在和它重叠的所有别的普通窗口（第 0 层）前面；插件管理 PRESENTED 了；
/// 起之前和起之后，系统的「当前程序」是同一个，而且不是哪个 finyard。
fn front(dist: &Path, tmp: &Path) -> R {
    let mut blocker = Session::start(&exe(dist), &fresh_home(tmp, "front-blocker"), &["--no-builtin"], Duration::from_secs(150))?;
    // 它就是用来被挡住的
    blocker.may_be_covered(true);
    blocker.ready()?;
    std::thread::sleep(Duration::from_secs(1));
    for i in 1..=5 {
        let before = cg::frontmost_pid()?;
        let mut s = Session::start(&exe(dist), &fresh_home(tmp, &format!("front{i}")), &[], Duration::from_secs(30))?;
        s.ready()?;
        let shown = presented_of(&mut s, "finyard.manager", Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(300));
        let after = cg::frontmost_pid()?;
        let wins = cg::windows()?;
        let me = wins.iter().position(|w| w.pid == s.pid()).ok_or("窗口列表里没有测试窗口")?;
        let mine = wins[me];
        let ahead: Vec<String> = wins[..me]
            .iter()
            .filter(|w| w.layer == 0 && w.pid != s.pid() && overlaps(w, &mine))
            .map(|w| format!("{w:?}"))
            .collect();
        let behind = wins[me + 1..].iter().filter(|w| w.layer == 0 && overlaps(w, &mine)).count();
        let blocked = wins[me + 1..].iter().any(|w| w.pid == blocker.pid());
        println!(
            "第 {i} 次：测试窗口 {mine:?} 在列表第 {me} 个；挡在它前面的普通窗口 {ahead:?}；在它后面、和它重叠的普通窗口 {behind} 个（挡人的窗口在后面：{blocked}）；当前程序 起前 {before} 起后 {after}"
        );
        shown?;
        s.quit()?;
        ensure(blocked, "挡人的窗口不在测试窗口后面（或者不在屏幕上），这一项没意义")?;
        ensure(ahead.is_empty(), format!("第 {i} 次有普通窗口挡在测试窗口前面"))?;
        ensure(before == after, format!("第 {i} 次起测试窗口前后当前程序变了：{before} → {after}"))?;
        ensure(after != s.pid() && after != blocker.pid(), format!("第 {i} 次当前程序是 finyard"))?;
        std::thread::sleep(Duration::from_millis(500));
    }
    blocker.quit()
}

/// 看不见算作废：用 `FINYARD_PROBE_HIDE=1` 跑一次 `presented`（会话起来后先把窗口藏 0.8 秒再显示，见 `Session::ready`），
/// 那一项要退出码 3，输出里有 OCCLUDED、写着被整个挡住。
fn covervoid(dist: &Path, tmp: &Path) -> R {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(me)
        .args(["presented".as_ref(), dist.as_os_str(), tmp.as_os_str()])
        .env("FINYARD_PROBE_HIDE", "1")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if t0.elapsed() > Duration::from_secs(150) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("藏过窗口的 presented 150 秒没结束".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut text = String::new();
    if let Some(mut o) = child.stdout.take() {
        use std::io::Read;
        o.read_to_string(&mut text).map_err(|e| e.to_string())?;
    }
    for l in text.lines() {
        println!("  | {l}");
    }
    println!("藏过窗口的 presented：退出码 {:?}", status.code());
    ensure(status.code() == Some(3), "窗口看不见过的那一项退出码不是 3")?;
    ensure(text.contains("OCCLUDED ") && text.contains("被整个挡住"), "输出里没写被挡住")
}

/// F2「连开 1 小时」：先热身 5 分钟，取第 5 分钟的值做基线，再完整跑 60 分钟，每分钟在场景循环的同一个点（停稳 5 秒后）
/// 记主程序的 footprint、线程数、打开的文件数。场景每分钟一轮：示例插件开一个新视图再关掉；每 5 分钟重启一次 ticker；
/// 每 10 分钟重启一次 spam（它一起来写 2.5 MB 标准错误，插件日志满 1 MB 换文件，所以约 10 分钟换一次）；每 10 分钟换一次主题。
/// 过的标准：60 个点每一个的内存 ≤ 基线 + 5 MB；线程数、文件数都等于基线；THREAD_STUCK 为 0。
/// `FINYARD_SOAK_MIN=<分钟>` 只给调试检查本身用（缩短正式那一段），结果不算数。
fn soak(dist: &Path, tmp: &Path) -> R {
    let minutes: u64 = std::env::var("FINYARD_SOAK_MIN").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    let warm: u64 = if minutes == 60 { 5 } else { 1 };
    if minutes != 60 {
        println!("FINYARD_SOAK_MIN={minutes}：调试用，结果不算数");
    }
    let home = fresh_home(tmp, "soak");
    install(dist, &home, "ticker", "test.ticker", &["ticker"], "ticker.slint")?;
    let d = home.join("plugins/spam");
    std::fs::create_dir_all(d.join("bin")).map_err(|e| e.to_string())?;
    std::fs::copy(dist.join("testkit/testkit"), d.join("bin/testkit")).map_err(|e| e.to_string())?;
    std::fs::write(
        d.join("plugin.toml"),
        "id = \"test.spam\"\nname = \"spam\"\nversion = \"0\"\nprotocol = 1\n[process]\nexec = \"bin/testkit\"\nargs = [\"spam\"]\n",
    )
    .map_err(|e| e.to_string())?;
    let total = Duration::from_secs((warm + minutes) * 60 + 300);
    let mut s = Session::start(&exe(dist), &home, &[], total)?;
    s.ready()?;
    // 先等 SCAN 再等 PRESENTED：启动时先扫插件目录；反过来等的话，等 PRESENTED 时会把先到的 SCAN 那一行丢掉（任务 16 后一半）
    s.wait_for("SCAN ", Duration::from_secs(3))?.ok_or("3 秒内没扫插件目录")?;
    presented_of(&mut s, "finyard.manager", Duration::from_secs(5))?;
    s.cmd("enable test.ticker")?;
    s.cmd("enable test.spam")?;
    s.cmd("split 0 lr")?;
    s.cmd("pick 1 test.ticker")?;
    presented_of(&mut s, "test.ticker", Duration::from_secs(5))?;
    s.quiet(true);
    let t0 = Instant::now();
    let mut base = None;
    let mut points = vec![];
    let mut dark = false;
    for m in 1..=(warm + minutes) {
        // 这一分钟的场景
        s.cmd("split 1 tb")?;
        let (r, _) = panes(&mut s)?;
        let newp = r.iter().map(|x| x.0).max().ok_or("没有分区")?;
        s.cmd(&format!("pick {newp} {EXAMPLE}"))?;
        presented_of(&mut s, EXAMPLE, Duration::from_secs(5)).map_err(|e| format!("第 {m} 分钟：{e}"))?;
        s.cmd(&format!("close {newp}"))?;
        if m % 5 == 0 {
            s.cmd("restart test.ticker")?;
        }
        if m % 10 == 0 {
            s.cmd("restart test.spam")?;
            dark = !dark;
            switch_theme(&mut s, if dark { "finyard.dark" } else { "finyard.light" })?;
        }
        // 停稳 5 秒后记一次
        std::thread::sleep(Duration::from_secs(5));
        let v = measure(&mut s, tmp)?;
        let logs = std::fs::read_dir(home.join("logs/plugins")).map(|d| d.count()).unwrap_or(0);
        println!(
            "第 {m} 分钟（{:.1} 分）：线程 {}，文件 {}，内存 {} 字节 = {:.2} MB；插件日志目录 {logs} 个文件",
            t0.elapsed().as_secs_f64() / 60.0,
            v.0,
            v.1,
            v.2,
            v.2 as f64 / 1048576.0
        );
        if m == warm {
            println!("基线（第 {warm} 分钟）");
            base = Some(v);
        } else if m > warm {
            points.push((m, v));
        }
        // 等到下一分钟的同一个点
        let next = Duration::from_secs(m * 60);
        if let Some(left) = next.checked_sub(t0.elapsed()) {
            std::thread::sleep(left);
        }
    }
    s.quiet(false);
    let stuck = session::THREAD_STUCK.load(std::sync::atomic::Ordering::SeqCst);
    ticker_ok(&s)?;
    s.quit()?;
    let base = base.ok_or("没有基线")?;
    let line = base.2 + 5 * 1024 * 1024;
    let worst = points.iter().map(|p| p.1.2).max().unwrap_or(0);
    let bad_mem: Vec<u64> = points.iter().filter(|p| p.1.2 > line).map(|p| p.0).collect();
    let bad_thr: Vec<(u64, i64)> = points.iter().filter(|p| p.1.0 != base.0).map(|p| (p.0, p.1.0)).collect();
    let bad_fd: Vec<(u64, i64)> = points.iter().filter(|p| p.1.1 != base.1).map(|p| (p.0, p.1.1)).collect();
    println!(
        "基线：线程 {}，文件 {}，内存 {} 字节；{} 个点，内存最大 {worst} 字节（比基线多 {:.2} MB，线 5 MB）",
        base.0,
        base.1,
        base.2,
        points.len(),
        (worst - base.2) as f64 / 1048576.0
    );
    println!("内存超线的点 {bad_mem:?}；线程数不等于基线的点 {bad_thr:?}；文件数不等于基线的点 {bad_fd:?}；THREAD_STUCK {stuck} 次");
    ensure(points.len() as u64 == minutes, "点数不对")?;
    ensure(bad_mem.is_empty(), "有点的内存超过基线 + 5 MB")?;
    ensure(bad_thr.is_empty(), "有点的线程数不等于基线")?;
    ensure(bad_fd.is_empty(), "有点的文件数不等于基线")?;
    ensure(stuck == 0, "有 THREAD_STUCK")?;
    ensure(minutes == 60, "FINYARD_SOAK_MIN 缩短了，结果不算数")
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_threads_not_started_by_gcd() {
        // 从真的 sample 输出里摘的：主线程、有名字的、没名字的自己起的线程都算，GCD worker 不算
        let text = "\
    10 Thread_1   DispatchQueue_1: com.apple.main-thread  (serial)
    + 10 start  (in dyld) + 6652  [0x18ce20d7c]
    10 Thread_2: finyard-host
    + 10 thread_start  (in libsystem_pthread.dylib) + 8  [0x18ceefcd0]
    10 Thread_3
    + 10 start_wqthread  (in libsystem_pthread.dylib) + 8  [0x18ceefcc4]
    10 Thread_4
    + 10 thread_start  (in libsystem_pthread.dylib) + 8  [0x18ceefcd0]
";
        assert_eq!(super::count_own_threads(text), 3);
    }
}
