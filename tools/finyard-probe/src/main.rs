//! finyard GPUI 固定桌面工作台虚拟屏端到端探针（不随主程序发行）。
//!
//! 用法：
//!   finyard-probe screen
//!   finyard-probe accept <dist 目录> <临时目录> [all|plugins|layout|theme|decl|canvas|memory]
//!   finyard-probe chat-latency <dist 目录> <临时目录>
//!   finyard-probe preview-check <finyard 可执行文件> <临时目录>
//!   finyard-probe capture <dist 目录> <临时目录> <截图输出目录>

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

const DEFAULT_WINSIZE: &str = "1440x810";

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
    if args.len() == 4 && args[0] == "capture" {
        run_and_exit(capture_screenshots(
            &PathBuf::from(&args[1]),
            &PathBuf::from(&args[2]),
            &PathBuf::from(&args[3]),
        ));
    }
    if (args.len() == 3 || args.len() == 4) && args[0] == "accept" {
        let dist = PathBuf::from(&args[1]);
        let tmp = PathBuf::from(&args[2]);
        let scope = args.get(3).map(String::as_str).unwrap_or("all");
        run_and_exit(accept(&dist, &tmp, scope));
    }
    eprintln!(
        "用法：\n  finyard-probe screen\n  finyard-probe accept <dist> <tmp> [all|plugins|layout|theme|decl|canvas|memory]\n  finyard-probe chat-latency <dist> <tmp>\n  finyard-probe preview-check <finyard_exe> <tmp>\n  finyard-probe capture <dist> <tmp> <out_dir>"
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
struct SlotRect {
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

fn query_panes(s: &mut Session) -> Result<(Vec<SlotRect>, Vec<DividerInfo>), String> {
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
                        panes.push(SlotRect { w: nums[2] });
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

fn query_wb_state(s: &mut Session) -> Result<String, String> {
    let lines = s.cmd("wb_state")?;
    lines
        .into_iter()
        .find_map(|l| l.strip_prefix("WB_STATE ").map(str::to_string))
        .ok_or_else(|| "wb_state 未返回 WB_STATE 行".into())
}

fn assert_wb_contains(state_json: &str, needle: &str, label: &str) -> R {
    if !state_json.contains(needle) {
        return Err(format!("[{label}] wb_state 缺少期望片段 {needle:?}，实际：{state_json}"));
    }
    Ok(())
}

fn query_content(s: &mut Session, slot: u64) -> Result<(u32, u32), String> {
    let lines = s.cmd(&format!("content {slot}"))?;
    let line = lines
        .iter()
        .find(|l| l.starts_with("CONTENT "))
        .ok_or_else(|| format!("content {slot} 未返回 CONTENT 行：{lines:?}"))?;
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

fn wait_window_id(pid: i32, timeout: Duration) -> Result<i64, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(id) = cg::window_id(pid)? {
            return Ok(id);
        }
        if Instant::now() >= deadline {
            return Err("窗口服务器中未检测到 finyard 真实窗口".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 独立验证旧版 v1 `layout.json` 平滑迁移：零配置损坏提示、零崩溃、直接进入固定工作台。
fn verify_v1_migration(exe: &Path, tmp: &Path) -> R {
    let home = tmp.join("home-v1-mig");
    std::fs::create_dir_all(&home).map_err(|e| format!("创建 v1 迁移临时目录失败：{e}"))?;
    let v1 = r#"{"version":1,"id":"old01234","next_pane":2,"window":{"w":1360.0,"h":768.0},"tree":{"pane":0},"panes":{"0":{"plugin":"finyard.manager"}},"focused":0}"#;
    std::fs::write(home.join("layout.json"), v1).map_err(|e| format!("写入 v1 layout.json 失败：{e}"))?;

    let mut s = Session::start(exe, &home, DEFAULT_WINSIZE, Duration::from_secs(60))?;
    s.quiet(true);
    let _ = s.wait_ready()?;
    let st = query_wb_state(&mut s)?;
    assert_wb_contains(&st, "\"main_view\":\"workspace_chat\"", "v1-migration")?;
    assert_wb_contains(&st, "\"legacy_pane_chrome\":false", "v1-migration")?;
    let notices = s.cmd("notices")?;
    if !notices.is_empty() {
        return Err(format!("旧版 v1 layout.json 迁移出现意外通知：{notices:?}"));
    }
    let front = s.assert_no_focus_theft("v1-migration")?;
    s.quit()?;
    println!("[layout:v1-mig] 旧版 v1 layout.json 平滑迁入固定工作台（0 损坏提示），前台={front}");
    Ok(())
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

    let mut s = Session::start(&exe, &home, DEFAULT_WINSIZE, Duration::from_secs(120))?;
    s.quiet(true);
    let (w0, h0) = s.wait_ready()?;
    println!("窗口就绪：{w0:.0}×{h0:.0}，前台={}", s.assert_no_focus_theft("ready")?);

    let _win_id = wait_window_id(s.pid(), Duration::from_secs(5))?;

    let run_all = scope == "all";
    let want = |name: &str| run_all || scope == name;

    // 1. 8 个内置进程插件 + 2 个内置主题发现与启动
    let status = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    println!(
        "[plugins] 全部 8/8 内置进程插件 running + 2/2 内置主题 enabled（总计 {} 条记录），前台={}",
        status.len(),
        s.assert_no_focus_theft("plugins")?
    );

    // 2. 固定工作台外壳骨架校验、侧边栏调宽/折叠、窗口缩放与旧自由分屏拒绝
    if want("layout") {
        let st0 = query_wb_state(&mut s)?;
        assert_wb_contains(&st0, "\"main_view\":\"workspace_chat\"", "initial")?;
        assert_wb_contains(&st0, "\"terminal_dock\":\"collapsed\"", "initial")?;
        assert_wb_contains(&st0, "\"legacy_pane_chrome\":false", "initial")?;
        assert_wb_contains(&st0, "\"default_backend\":null", "initial")?;
        assert_wb_contains(&st0, "\"visible_slots\":[1,2]", "initial")?;
        if st0.contains("\"open_slots\":[1,2,3,6") || st0.contains(",6") || st0.contains(",7") {
            return Err(format!("首屏不应默认打开插件管理(6)或示例(7)：{st0}"));
        }

        // 旧式自由分屏命令必须被固定工作台拒绝
        if s.cmd("split 0 lr").is_ok() {
            return Err("固定工作台模式未拒绝旧式 split 命令".into());
        }

        // 拖动侧边栏分隔线与折叠/展开侧边栏
        let (panes0, divs0) = query_panes(&mut s)?;
        if panes0.len() != 2 || divs0.len() != 1 || !divs0[0].lr {
            return Err(format!("首屏槽位/分隔线异常：panes={panes0:?} divs={divs0:?}"));
        }
        let sb_before = panes0[0].w;
        let d = &divs0[0];
        let x1 = d.x + d.w / 2.0;
        let y1 = d.y + d.h / 2.0;
        s.cmd(&format!("drag {:.1} {:.1} {:.1} {:.1}", x1, y1, x1 + 60.0, y1))?;
        let (panes_drag, _) = query_panes(&mut s)?;
        if panes_drag[0].w <= sb_before + 20.0 {
            return Err(format!("侧边栏拖动未生效：before={sb_before:.1}, after={:.1}", panes_drag[0].w));
        }

        s.cmd("wb_sidebar toggle")?;
        let st_collapsed = query_wb_state(&mut s)?;
        assert_wb_contains(&st_collapsed, "\"sidebar_collapsed\":true", "sidebar-collapse")?;
        s.cmd("wb_sidebar show")?;
        s.cmd("wb_sidebar 264")?;

        s.cmd("resize 1280 740")?;
        let wins = s.cmd("winsize")?;
        if !wins.iter().any(|l| l == "WINSIZE 1280 740") {
            return Err(format!("resize 未同步生效：{wins:?}"));
        }
        let (cw, ch) = query_content(&mut s, 2)?;
        if cw == 0 || ch == 0 {
            return Err(format!("缩放后主舞台内容尺寸无效：{cw}×{ch}"));
        }
        s.cmd("resize 1440 810")?;
        println!(
            "[layout] 首屏即 WorkspaceChat（零旧调试栏）+ 侧栏拖动({sb_before:.0}→{:.0}) + 折叠/展开 + 缩放(1280×740→1440×810) 全通，前台={}",
            panes_drag[0].w,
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

    // 4. 全部 4 个主视图与 3 个设置子页切换 + 声明式插件零错误渲染
    if want("decl") {
        for (view_arg, expected_key, check_slot) in [
            ("needs", "needs_queue", Some(3u64)),
            ("agents", "agent_manager", None),
            ("settings:general", "settings:general", None),
            ("settings:plugins", "settings:plugins", Some(6u64)),
            ("settings:example", "settings:example", Some(7u64)),
            ("chat", "workspace_chat", Some(2u64)),
        ] {
            s.cmd(&format!("wb_view {view_arg}"))?;
            std::thread::sleep(Duration::from_millis(240));
            let st = query_wb_state(&mut s)?;
            assert_wb_contains(&st, &format!("\"main_view\":\"{expected_key}\""), view_arg)?;
            if let Some(slot) = check_slot {
                let (cw, ch) = query_content(&mut s, slot)?;
                if cw < 200 || ch < 200 {
                    return Err(format!("视图 {view_arg} 槽位 {slot} 渲染区域异常：{cw}×{ch}"));
                }
            }
            check_no_error_notices(&mut s, view_arg)?;
            if view_arg == "settings:example" {
                s.cmd("invoke 7 greet [\"finyard\"]")?;
                std::thread::sleep(Duration::from_millis(120));
                check_no_error_notices(&mut s, "finyard.example:greet")?;
            }
        }
        println!(
            "[decl] 4 主视图 + 3 设置子页（chat/needs/agents/general/plugins/example）切换与回调零报错，前台={}",
            s.assert_no_focus_theft("decl")?
        );
    }

    // 5. 终端底抽屉展开 + 高频刷屏纹理零泄漏 + 切右分屏 + 收起不杀进程
    if want("canvas") {
        s.cmd("wb_term bottom 0.36")?;
        let first_deadline = Instant::now() + Duration::from_secs(10);
        while s.canvas_samples().is_empty() {
            if Instant::now() >= first_deadline {
                return Err("finyard.term 10 秒内未收到首帧 CANVAS_FRAME".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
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
            "[canvas:term] 底抽屉高频刷屏帧={new_frames}（累计 created={} dropped={} live={} reallocs={} size={}）延迟 p50={p50:.2}ms p95={p95:.2}ms max={max_ms:.2}ms",
            last.created, last.dropped, last.live, last.reallocs, last.size
        );

        // 切到右侧分屏终端并校验几何变化、0 闪退
        let (bw, bh) = query_content(&mut s, 4)?;
        s.cmd("wb_term right 0.40")?;
        std::thread::sleep(Duration::from_millis(250));
        let (rw, rh) = query_content(&mut s, 4)?;
        if rw >= bw || rh <= bh {
            return Err(format!("终端底抽屉→右分屏尺寸未正确变化：bottom={bw}×{bh} right={rw}×{rh}"));
        }

        // 收起终端：隐藏但不杀死 SLOT_TERM 进程
        s.cmd("wb_term collapsed")?;
        std::thread::sleep(Duration::from_millis(180));
        let st_term_off = query_wb_state(&mut s)?;
        assert_wb_contains(&st_term_off, "\"terminal_dock\":\"collapsed\"", "term-collapse")?;
        if !st_term_off.contains(",4") && !st_term_off.contains("[4") {
            return Err(format!("收起终端后 SLOT_TERM(4) 应继续保活在 open_slots 中：{st_term_off}"));
        }

        let st_after = parse_status(&s.cmd("status")?);
        if st_after.get("finyard.ssh").map(|(st, _)| st.as_str()) != Some("running") {
            return Err(format!("finyard.ssh 未保持 running：{:?}", st_after.get("finyard.ssh")));
        }
        check_no_error_notices(&mut s, "canvas")?;
        println!(
            "[canvas:dock] 终端底抽屉({bw}×{bh})→右分屏({rw}×{rh})→收起保活全通，前台={}",
            s.assert_no_focus_theft("canvas")?
        );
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

    // 附加独立验证旧版 v1 layout.json 平滑迁移
    if want("layout") {
        verify_v1_migration(&exe, tmp)?;
    }

    let (front1_pid, front1_name) = cg::frontmost_app()?;
    println!("退出后前台应用：{front1_name}(pid={front1_pid})，全程零抢焦点");
    Ok(())
}

fn capture_window_png(win_id: i64, out_path: &Path) -> R {
    let status = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-x", "-o", "-l", &win_id.to_string(), &out_path.to_string_lossy()])
        .status()
        .map_err(|e| format!("调用 screencapture 失败：{e}"))?;
    if !status.success() {
        return Err(format!("screencapture 退出码非 0：{status}"));
    }
    let meta = std::fs::metadata(out_path).map_err(|e| format!("截图文件不存在：{} ({e})", out_path.display()))?;
    if meta.len() < 4096 {
        return Err(format!("截图文件体积过小：{} bytes ({})", meta.len(), out_path.display()));
    }
    println!("[capture] 已保存 {}（{} bytes）", out_path.display(), meta.len());
    Ok(())
}

fn capture_screenshots(dist: &Path, tmp: &Path, out_dir: &Path) -> R {
    let exe = dist.join("finyard");
    if !exe.is_file() {
        return Err(format!("找不到主程序：{}", exe.display()));
    }
    let home = tmp.join("home-capture");
    std::fs::create_dir_all(&home).map_err(|e| format!("创建临时 FINYARD_HOME 失败：{e}"))?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("创建截图输出目录失败：{e}"))?;

    let mut s = Session::start(&exe, &home, DEFAULT_WINSIZE, Duration::from_secs(120))?;
    s.quiet(true);
    let (w, h) = s.wait_ready()?;
    let win_id = wait_window_id(s.pid(), Duration::from_secs(5))?;
    let _ = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    println!(
        "[capture] 窗口就绪 {w:.0}×{h:.0}，win_id={win_id}，前台={}",
        s.assert_no_focus_theft("cap-ready")?
    );

    // 1. 浅色默认工作台首屏
    s.cmd("theme light")?;
    s.cmd("wb_view chat")?;
    s.cmd("wb_term collapsed")?;
    std::thread::sleep(Duration::from_millis(600));
    s.cmd("redraw")?;
    std::thread::sleep(Duration::from_millis(250));
    capture_window_png(win_id, &out_dir.join("finyard-wb-w2-light.png"))?;
    let _ = s.assert_no_focus_theft("cap-light")?;

    // 2. 深色 + 底部终端展开
    s.cmd("theme dark")?;
    s.cmd("wb_term bottom 0.38")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.canvas_samples().is_empty() {
        if Instant::now() >= deadline {
            return Err("截图模式等待终端首帧超时".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    s.cmd("type echo 'finyard W2 固定工作台终端（仅服务人）' && uname -sm")?;
    s.cmd("key enter")?;
    std::thread::sleep(Duration::from_millis(650));
    s.cmd("redraw")?;
    std::thread::sleep(Duration::from_millis(250));
    capture_window_png(win_id, &out_dir.join("finyard-wb-w2-dark-term.png"))?;
    let _ = s.assert_no_focus_theft("cap-dark-term")?;

    // 3. 设置 → 插件管理页
    s.cmd("theme light")?;
    s.cmd("wb_term collapsed")?;
    s.cmd("wb_view settings:plugins")?;
    std::thread::sleep(Duration::from_millis(700));
    s.cmd("redraw")?;
    std::thread::sleep(Duration::from_millis(250));
    capture_window_png(win_id, &out_dir.join("finyard-wb-w2-settings-plugins.png"))?;
    let _ = s.assert_no_focus_theft("cap-settings-plugins")?;

    s.quit()?;
    Ok(())
}

fn chat_latency(dist: &Path, tmp: &Path) -> R {
    let exe = dist.join("finyard");
    if !exe.is_file() {
        return Err(format!("找不到主程序：{}", exe.display()));
    }
    let home = tmp.join("home-chat-latency");
    std::fs::create_dir_all(&home).map_err(|e| format!("创建临时 FINYARD_HOME 失败：{e}"))?;

    let mut s = Session::start(&exe, &home, DEFAULT_WINSIZE, Duration::from_secs(90))?;
    s.quiet(true);
    let _ = s.wait_ready()?;
    let _ = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    s.cmd("wb_view chat")?;
    std::thread::sleep(Duration::from_millis(300));
    check_no_error_notices(&mut s, "finyard.chat")?;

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
    let mut s = Session::start(exe, &home, DEFAULT_WINSIZE, Duration::from_secs(60))?;
    s.quiet(true);
    let (w, h) = s.wait_ready()?;

    let _win_id = wait_window_id(s.pid(), Duration::from_secs(5))?;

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
