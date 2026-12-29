//! finyard GPUI 虚拟屏端到端探针（不随主程序发行）。
//!
//! 用法：
//!   finyard-probe screen
//!   finyard-probe accept <dist 目录> <临时目录> [all|plugins|layout|theme|decl|canvas|memory]
//!   finyard-probe chat-latency <dist 目录> <临时目录>
//!   finyard-probe preview-check <finyard 可执行文件> <临时目录>

mod cg;
mod session;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use session::Session;

type R = Result<(), String>;

const BUILTIN_PROCS: &[&str] = &[
    "finyard.acp",
    "finyard.chat",
    "finyard.example",
    "finyard.manager",
    "finyard.needs",
    "finyard.ssh",
    "finyard.term",
    "finyard.workspaces",
];

const BUILTIN_THEMES: &[&str] = &["finyard.light", "finyard.dark"];

const DECL_PLUGINS: &[&str] = &["finyard.manager", "finyard.workspaces", "finyard.needs", "finyard.chat", "finyard.example"];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && args[0] == "screen" {
        std::process::exit(check_screen());
    }
    if args.len() == 3 && args[0] == "chat-latency" {
        run_and_exit(chat_latency(&PathBuf::from(&args[1]), &PathBuf::from(&args[2])));
    }
    if args.len() == 3 && args[0] == "preview-check" {
        run_and_exit(preview_check(&PathBuf::from(&args[1]), &PathBuf::from(&args[2])));
    }
    if (args.len() == 3 || args.len() == 4) && args[0] == "accept" {
        let dist = PathBuf::from(&args[1]);
        let tmp = PathBuf::from(&args[2]);
        let scope = args.get(3).map(String::as_str).unwrap_or("all");
        run_and_exit(accept(&dist, &tmp, scope));
    }
    eprintln!(
        "用法：\n  finyard-probe screen\n  finyard-probe accept <dist> <tmp> [all|plugins|layout|theme|decl|canvas|memory]\n  finyard-probe chat-latency <dist> <tmp>\n  finyard-probe preview-check <finyard_exe> <tmp>"
    );
    std::process::exit(64);
}

fn run_and_exit(res: R) {
    match res {
        Ok(()) => {
            println!("结果：通过");
            std::process::exit(0);
        }
        Err(e) => {
            println!("结果：失败：{e}");
            std::process::exit(1);
        }
    }
}

fn check_screen() -> i32 {
    let want = cg::test_display();
    match cg::screen_names() {
        Ok(names) => {
            let has_virtual = names.iter().any(|n| n.contains("虚拟") || n.to_ascii_lowercase().contains("virtual"));
            let matched = if want.eq_ignore_ascii_case("virtual") {
                has_virtual || names.len() >= 2
            } else {
                names.iter().any(|n| n.to_lowercase().contains(&want.to_lowercase()))
            };
            println!("目标屏幕设置：FINYARD_TEST_DISPLAY={want}；当前显示器列表：{names:?}");
            if matched {
                0
            } else if !names.is_empty() {
                println!("提示：未检测到独立虚拟屏，finyard 将回退到无焦点窗口模式（focus=false）");
                0
            } else {
                println!("未枚举到可用显示器");
                4
            }
        }
        Err(e) => {
            println!("查询显示器失败：{e}");
            1
        }
    }
}

fn parse_status(lines: &[String]) -> BTreeMap<String, (String, String)> {
    let mut map = BTreeMap::new();
    for line in lines {
        let Some(rest) = line.strip_prefix("STATUS ") else { continue };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() >= 2 {
            let reason = rest.split("reason=").nth(1).unwrap_or("").trim().to_string();
            map.insert(parts[0].to_string(), (parts[1].to_string(), reason));
        }
    }
    map
}

fn wait_builtin_plugins(s: &mut Session, timeout: Duration) -> Result<BTreeMap<String, (String, String)>, String> {
    let until = Instant::now() + timeout;
    loop {
        let lines = s.cmd("status")?;
        let map = parse_status(&lines);
        let procs_ok = BUILTIN_PROCS.iter().all(|id| map.get(*id).is_some_and(|(st, _)| st == "running"));
        let themes_ok = BUILTIN_THEMES.iter().all(|id| map.get(*id).is_some_and(|(st, _)| st == "enabled"));
        if procs_ok && themes_ok {
            let unexpected: Vec<&String> = map
                .keys()
                .filter(|id| !BUILTIN_PROCS.contains(&id.as_str()) && !BUILTIN_THEMES.contains(&id.as_str()))
                .collect();
            if !unexpected.is_empty() {
                return Err(format!("检测到预期之外的内置插件残留：{unexpected:?}"));
            }
            return Ok(map);
        }
        if Instant::now() >= until {
            let mut missing = Vec::new();
            for id in BUILTIN_PROCS {
                match map.get(*id) {
                    Some((st, r)) if st != "running" => missing.push(format!("{id}={st}({r})")),
                    None => missing.push(format!("{id}=missing")),
                    _ => {}
                }
            }
            for id in BUILTIN_THEMES {
                match map.get(*id) {
                    Some((st, r)) if st != "enabled" => missing.push(format!("{id}={st}({r})")),
                    None => missing.push(format!("{id}=missing")),
                    _ => {}
                }
            }
            return Err(format!("等待全部 8 插件 + 2 主题就绪超时：{missing:?}"));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[derive(Clone, Debug)]
struct PaneRect {
    w: f64,
}

#[derive(Clone, Debug)]
struct DividerInfo {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    lr: bool,
}

fn query_panes(s: &mut Session) -> Result<(Vec<PaneRect>, Vec<DividerInfo>), String> {
    let lines = s.cmd("panes")?;
    let mut panes = Vec::new();
    let mut divs = Vec::new();
    for line in &lines {
        if let Some(rest) = line.strip_prefix("PANES ") {
            for tok in rest.split_whitespace() {
                if tok.starts_with("area=") {
                    continue;
                }
                if let Some((_, coords)) = tok.split_once(':') {
                    let nums: Vec<f64> = coords.split(',').filter_map(|v| v.parse().ok()).collect();
                    if nums.len() == 4 {
                        panes.push(PaneRect { w: nums[2] });
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("DIVIDERS") {
            for tok in rest.split_whitespace() {
                let segs: Vec<&str> = tok.split(':').collect();
                if segs.len() == 3 {
                    let nums: Vec<f64> = segs[1].split(',').filter_map(|v| v.parse().ok()).collect();
                    if nums.len() == 4 {
                        divs.push(DividerInfo {
                            x: nums[0],
                            y: nums[1],
                            w: nums[2],
                            h: nums[3],
                            lr: segs[2] == "lr",
                        });
                    }
                }
            }
        }
    }
    Ok((panes, divs))
}

fn query_content(s: &mut Session, pane: u64) -> Result<(u32, u32), String> {
    let lines = s.cmd(&format!("content {pane}"))?;
    let line = lines
        .iter()
        .find(|l| l.starts_with("CONTENT "))
        .ok_or_else(|| format!("content {pane} 未返回 CONTENT 行：{lines:?}"))?;
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return Err(format!("CONTENT 格式异常：{line}"));
    }
    let w = parts[2].parse().map_err(|_| format!("CONTENT 宽度异常：{line}"))?;
    let h = parts[3].parse().map_err(|_| format!("CONTENT 高度异常：{line}"))?;
    Ok((w, h))
}

fn check_no_error_notices(s: &mut Session, ctx_label: &str) -> R {
    let lines = s.cmd("notices")?;
    for line in &lines {
        if line.contains(" Err ") || line.contains(" Error ") {
            return Err(format!("[{ctx_label}] 出现错误通知条：{line}"));
        }
    }
    Ok(())
}

fn query_metric_u64(s: &mut Session, cmd: &str, prefix: &str) -> Result<u64, String> {
    let lines = s.cmd(cmd)?;
    let line = lines
        .iter()
        .find(|l| l.starts_with(prefix))
        .ok_or_else(|| format!("{cmd} 未返回 {prefix}：{lines:?}"))?;
    line.strip_prefix(prefix)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .ok_or_else(|| format!("{prefix} 数值解析失败：{line}"))
}

fn percentile_ms(samples_us: &mut [u64], pct: f64) -> f64 {
    if samples_us.is_empty() {
        return 0.0;
    }
    samples_us.sort_unstable();
    let idx = (((samples_us.len() - 1) as f64) * pct).round() as usize;
    samples_us[idx.min(samples_us.len() - 1)] as f64 / 1000.0
}

fn accept(dist: &Path, tmp: &Path, scope: &str) -> R {
    let exe = dist.join("finyard");
    if !exe.is_file() {
        return Err(format!("找不到主程序：{}", exe.display()));
    }
    let home = tmp.join(format!("home-{scope}"));
    std::fs::create_dir_all(&home).map_err(|e| format!("创建临时 FINYARD_HOME 失败：{e}"))?;

    let (front0_pid, front0_name) = cg::frontmost_app()?;
    println!("启动前前台应用：{front0_name}(pid={front0_pid})");

    let mut s = Session::start(&exe, &home, "1280x820", Duration::from_secs(120))?;
    s.quiet(true);
    let (w0, h0) = s.wait_ready()?;
    println!("窗口就绪：{w0:.0}×{h0:.0}，前台={}", s.assert_no_focus_theft("ready")?);

    // 校验真实系统窗口存在
    let win_deadline = Instant::now() + Duration::from_secs(5);
    while !cg::has_window(s.pid())? {
        if Instant::now() >= win_deadline {
            return Err("窗口服务器中未检测到 finyard 真实窗口".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let run_all = scope == "all";
    let want = |name: &str| run_all || scope == name;

    // 1. 8 个内置进程插件 + 2 个内置主题发现与启动
    let status = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    println!(
        "[plugins] 全部 8/8 内置进程插件 running + 2/2 内置主题 enabled（总计 {} 条记录），前台={}",
        status.len(),
        s.assert_no_focus_theft("plugins")?
    );

    // 2. 二元切分、分隔线拖动、窗口缩放与关闭还原
    if want("layout") {
        s.cmd("split 0 lr")?;
        let (panes2, divs1) = query_panes(&mut s)?;
        if panes2.len() != 2 || divs1.len() != 1 || !divs1[0].lr {
            return Err(format!("split 0 lr 结果异常：panes={panes2:?} divs={divs1:?}"));
        }
        let w_before = panes2[0].w;
        let d = &divs1[0];
        let x1 = d.x + d.w / 2.0;
        let y1 = d.y + d.h / 2.0;
        s.cmd(&format!("drag {:.1} {:.1} {:.1} {:.1}", x1, y1, x1 + 80.0, y1))?;
        let (panes_after_drag, _) = query_panes(&mut s)?;
        if panes_after_drag[0].w <= w_before + 20.0 {
            return Err(format!("分隔线拖动未生效：before={w_before:.1}, after={:.1}", panes_after_drag[0].w));
        }
        s.cmd("split 1 tb")?;
        let (panes3, divs2) = query_panes(&mut s)?;
        if panes3.len() != 3 || divs2.len() != 2 {
            return Err(format!("split 1 tb 结果异常：panes={panes3:?} divs={divs2:?}"));
        }
        s.cmd("resize 1120 740")?;
        let wins = s.cmd("winsize")?;
        if !wins.iter().any(|l| l == "WINSIZE 1120 740") {
            return Err(format!("resize 未同步生效：{wins:?}"));
        }
        let (cw, ch) = query_content(&mut s, 0)?;
        if cw == 0 || ch == 0 {
            return Err(format!("缩放后分区内容尺寸无效：{cw}×{ch}"));
        }
        s.cmd("resize 1280 820")?;
        s.cmd("close 2")?;
        s.cmd("close 1")?;
        let (panes1, divs0) = query_panes(&mut s)?;
        if panes1.len() != 1 || !divs0.is_empty() {
            return Err(format!("关闭分区后未还原单分区：panes={panes1:?} divs={divs0:?}"));
        }
        println!(
            "[layout] 分屏(1→2→3) + 拖动({w_before:.0}→{:.0}) + 缩放(1120×740) + 还原(1) 全通，前台={}",
            panes_after_drag[0].w,
            s.assert_no_focus_theft("layout")?
        );
    }

    // 3. 明/暗主题切换
    if want("theme") {
        let dark = s.cmd("theme dark")?;
        if !dark.iter().any(|l| l == "THEME finyard.dark") {
            return Err(format!("切换深色主题失败：{dark:?}"));
        }
        let light = s.cmd("theme light")?;
        if !light.iter().any(|l| l == "THEME finyard.light") {
            return Err(format!("切换浅色主题失败：{light:?}"));
        }
        println!("[theme] 浅色 ↔ 深色实时切换全通，前台={}", s.assert_no_focus_theft("theme")?);
    }

    // 4. 5 个声明式界面插件切换与零错误渲染
    if want("decl") {
        for plugin in DECL_PLUGINS {
            s.cmd(&format!("pick 0 {plugin}"))?;
            std::thread::sleep(Duration::from_millis(220));
            let (cw, ch) = query_content(&mut s, 0)?;
            if cw < 200 || ch < 200 {
                return Err(format!("声明式插件 {plugin} 渲染区域异常：{cw}×{ch}"));
            }
            check_no_error_notices(&mut s, plugin)?;
        }
        // 在 example 插件执行一次真实声明式事件回调
        s.cmd("invoke 0 greet [\"finyard\"]")?;
        std::thread::sleep(Duration::from_millis(120));
        check_no_error_notices(&mut s, "finyard.example:greet")?;
        println!(
            "[decl] 5 个声明式插件（{}）切换与回调零报错，前台={}",
            DECL_PLUGINS.join("/"),
            s.assert_no_focus_theft("decl")?
        );
    }

    // 5. finyard.term 真实命令执行 + 高频刷屏纹理零泄漏 + 延迟统计 + finyard.ssh 加载
    if want("canvas") {
        s.cmd("pick 0 finyard.term")?;
        let first_deadline = Instant::now() + Duration::from_secs(10);
        while s.canvas_samples().is_empty() {
            if Instant::now() >= first_deadline {
                return Err("finyard.term 10 秒内未收到首帧 CANVAS_FRAME".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // 等 shell 提示符就绪后执行高频刷屏命令（彩色 + 中文输出）
        std::thread::sleep(Duration::from_millis(450));
        let before_count = s.canvas_samples().len();
        s.cmd("type for i in $(seq 1 160); do printf '\\033[32m#%03d\\033[0m GPUI终端画布验收\\n' \"$i\"; done; echo __FINYARD_ACCEPT_DONE__")?;
        s.cmd("key enter")?;

        let burst_deadline = Instant::now() + Duration::from_secs(8);
        let mut last_len = before_count;
        let mut quiet_ticks = 0u32;
        while Instant::now() < burst_deadline {
            std::thread::sleep(Duration::from_millis(120));
            let cur_len = s.canvas_samples().len();
            if cur_len > last_len {
                last_len = cur_len;
                quiet_ticks = 0;
            } else if cur_len > before_count + 3 {
                quiet_ticks += 1;
                if quiet_ticks >= 5 {
                    break;
                }
            }
        }

        let samples = s.canvas_samples();
        let new_frames = samples.len().saturating_sub(before_count);
        if new_frames < 2 {
            return Err(format!("finyard.term 高频刷屏帧数不足：before={before_count}, after={}", samples.len()));
        }
        let last = samples.last().ok_or("缺少画布采样")?;
        if last.live != 1 {
            return Err(format!("画布纹理泄漏：live={}（期望 1），last={last:?}", last.live));
        }
        if last.dropped + 1 != last.created {
            return Err(format!(
                "画布纹理释放数不匹配：created={} dropped={}（期望 dropped == created - 1）",
                last.created, last.dropped
            ));
        }
        if last.reallocs > 4 {
            return Err(format!("画布后备缓冲重分配过多：reallocs={}", last.reallocs));
        }
        let mut lat: Vec<u64> = samples[before_count..].iter().map(|x| x.latency_us).collect();
        let p50 = percentile_ms(&mut lat, 0.50);
        let p95 = percentile_ms(&mut lat, 0.95);
        let max_ms = *lat.last().unwrap_or(&0) as f64 / 1000.0;
        println!(
            "[canvas:term] 高频刷屏帧={new_frames}（累计 created={} dropped={} live={} reallocs={} size={}）延迟 p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms",
            last.created, last.dropped, last.live, last.reallocs, last.size
        );

        // 加载 finyard.ssh 并验证正常渲染（若弹出首次 ~/.ssh/config 导入确认框则干净取消）
        s.cmd("split 0 lr")?;
        s.cmd("pick 1 finyard.ssh")?;
        std::thread::sleep(Duration::from_millis(500));
        let cf_lines = s.cmd("confirm 1")?;
        if let Some(open_line) = cf_lines.iter().find(|l| l.starts_with("CONFIRM 1 open "))
            && let Some(key_s) = open_line.split("key=").nth(1).and_then(|v| v.split_whitespace().next())
            && let Ok(key) = key_s.parse::<i32>()
        {
            s.cmd(&format!("cfanswer {key} 1"))?;
            std::thread::sleep(Duration::from_millis(150));
        }
        let st_after_ssh = parse_status(&s.cmd("status")?);
        if st_after_ssh.get("finyard.ssh").map(|(st, _)| st.as_str()) != Some("running") {
            return Err(format!("finyard.ssh 未保持 running：{:?}", st_after_ssh.get("finyard.ssh")));
        }
        check_no_error_notices(&mut s, "finyard.ssh")?;
        s.cmd("close 1")?;
        // 切回 manager，避免关闭终端时触发进程守护弹窗阻塞退出测试
        s.cmd("pick 0 finyard.manager")?;
        std::thread::sleep(Duration::from_millis(150));
        println!("[canvas:ssh] finyard.ssh 正常加载且 0 报错，前台={}", s.assert_no_focus_theft("canvas")?);
    }

    // 6. 稳态内存门禁与退出回收
    if want("memory") {
        std::thread::sleep(Duration::from_millis(300));
        let mem_bytes = query_metric_u64(&mut s, "mem", "MEM ")?;
        let ext_bytes = cg::footprint(s.pid()).unwrap_or(mem_bytes);
        let threads = query_metric_u64(&mut s, "threads", "THREADS ")?;
        let fds = query_metric_u64(&mut s, "fds", "FDS ")?;
        let mem_mib = mem_bytes.max(ext_bytes) as f64 / (1024.0 * 1024.0);
        let gate_mib = 300.0;
        if mem_mib > gate_mib {
            return Err(format!("稳态物理内存超标：{mem_mib:.2} MiB > {gate_mib:.0} MiB"));
        }
        println!(
            "[memory] 稳态 phys_footprint={mem_mib:.2} MiB（门禁 ≤ {gate_mib:.0} MiB），threads={threads}，fds={fds}，前台={}",
            s.assert_no_focus_theft("memory")?
        );
    }

    let stderr_extra = s.stderr_lines();
    if !stderr_extra.is_empty() {
        println!("提示：stderr 额外输出 {} 行（首行：{}）", stderr_extra.len(), stderr_extra[0]);
    }
    s.quit()?;
    let (front1_pid, front1_name) = cg::frontmost_app()?;
    println!("退出后前台应用：{front1_name}(pid={front1_pid})，全程零抢焦点");
    Ok(())
}

fn chat_latency(dist: &Path, tmp: &Path) -> R {
    let exe = dist.join("finyard");
    if !exe.is_file() {
        return Err(format!("找不到主程序：{}", exe.display()));
    }
    let home = tmp.join("home-chat-latency");
    std::fs::create_dir_all(&home).map_err(|e| format!("创建临时 FINYARD_HOME 失败：{e}"))?;

    let mut s = Session::start(&exe, &home, "1280x820", Duration::from_secs(90))?;
    s.quiet(true);
    let _ = s.wait_ready()?;
    let _ = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    s.cmd("pick 0 finyard.chat")?;
    std::thread::sleep(Duration::from_millis(300));
    check_no_error_notices(&mut s, "finyard.chat")?;

    // 在 finyard.chat 激活状态下测量 20 轮交互/重绘往返延迟
    let mut rtt_us = Vec::with_capacity(20);
    for i in 0..20 {
        let t0 = Instant::now();
        let theme_cmd = if i % 2 == 0 { "theme dark" } else { "theme light" };
        s.cmd(theme_cmd)?;
        s.cmd("redraw")?;
        rtt_us.push(t0.elapsed().as_micros() as u64);
    }
    let p50 = percentile_ms(&mut rtt_us, 0.50);
    let p95 = percentile_ms(&mut rtt_us, 0.95);
    let max_ms = *rtt_us.last().unwrap_or(&0) as f64 / 1000.0;
    let mem_bytes = query_metric_u64(&mut s, "mem", "MEM ")?;
    let mem_mib = mem_bytes as f64 / (1024.0 * 1024.0);
    let front = s.assert_no_focus_theft("chat-latency")?;

    println!("RESULT chat_window_rtt p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms mem={mem_mib:.2}MiB front={front}");
    if p95 > 120.0 {
        return Err(format!("对话窗口重绘 p95 延迟过高：{p95:.2} ms > 120 ms"));
    }
    s.quit()?;
    Ok(())
}

fn preview_check(exe: &Path, tmp: &Path) -> R {
    if !exe.is_file() {
        return Err(format!("找不到预览包可执行文件：{}", exe.display()));
    }
    let home = tmp.join("home-preview");
    std::fs::create_dir_all(&home).map_err(|e| format!("创建临时 FINYARD_HOME 失败：{e}"))?;

    let (front0_pid, front0_name) = cg::frontmost_app()?;
    let mut s = Session::start(exe, &home, "1280x820", Duration::from_secs(60))?;
    s.quiet(true);
    let (w, h) = s.wait_ready()?;

    let win_deadline = Instant::now() + Duration::from_secs(5);
    while !cg::has_window(s.pid())? {
        if Instant::now() >= win_deadline {
            return Err("预览包启动后未在窗口服务器中检测到真窗口".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let status = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    let mem_bytes = query_metric_u64(&mut s, "mem", "MEM ")?;
    let mem_mib = mem_bytes as f64 / (1024.0 * 1024.0);
    let front_mid = s.assert_no_focus_theft("preview-ready")?;
    s.quit()?;
    let (front1_pid, front1_name) = cg::frontmost_app()?;
    println!(
        "[preview-check] 独立启动成功：{}，窗口={w:.0}×{h:.0}，插件=8/8 running + 2/2 themes（总 {} 条），mem={mem_mib:.2} MiB，前台 {front0_name}(pid={front0_pid}) → {front_mid} → {front1_name}(pid={front1_pid})",
        exe.display(),
        status.len()
    );
    Ok(())
}
