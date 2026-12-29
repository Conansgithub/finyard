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

fn query_wb_context(s: &mut Session) -> Result<String, String> {
    let lines = s.cmd("wb_context")?;
    lines
        .into_iter()
        .find_map(|l| l.strip_prefix("WB_CONTEXT ").map(str::to_string))
        .ok_or_else(|| "wb_context 未返回 WB_CONTEXT 行".into())
}

fn query_wb_canvas_metrics(s: &mut Session) -> Result<String, String> {
    let lines = s.cmd("wb_canvas_metrics")?;
    lines
        .into_iter()
        .find_map(|l| l.strip_prefix("WB_CANVAS_METRICS ").map(str::to_string))
        .ok_or_else(|| "wb_canvas_metrics 未返回 WB_CANVAS_METRICS 行".into())
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let rest = json.split(&pat).nth(1)?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok()
}

fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let rest = json.split(&pat).nth(1)?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn find_fake_acp_bin(dist: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FAKE_ACP_BIN") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let exe = std::env::current_exe().ok()?;
    for dir in exe.ancestors().skip(1).take(4) {
        let cand = dir.join("fake-acp");
        if cand.is_file() {
            return Some(cand);
        }
    }
    let sibling = dist.join("fake-acp");
    sibling.is_file().then_some(sibling)
}

/// 在隔离临时目录初始化真实测试 git 仓库（主工作区 `main` + 第二独立工作区 `feat/w3`）。
fn init_test_git_worktrees(tmp: &Path, tag: &str) -> Result<(PathBuf, PathBuf), String> {
    let repo = tmp.join(format!("repo-{tag}"));
    let wt2 = tmp.join(format!("repo-{tag}-w3"));
    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&wt2);
    std::fs::create_dir_all(&repo).map_err(|e| format!("创建测试仓库失败：{e}"))?;
    let run_git = |cwd: &Path, args: &[&str]| -> R {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "finyard-test")
            .env("GIT_AUTHOR_EMAIL", "test@finyard.local")
            .env("GIT_COMMITTER_NAME", "finyard-test")
            .env("GIT_COMMITTER_EMAIL", "test@finyard.local")
            .output()
            .map_err(|e| format!("执行 git {:?} 失败：{e}", args))?;
        if !out.status.success() {
            return Err(format!("git {:?} 失败：{}", args, String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(())
    };
    run_git(&repo, &["init", "-b", "main"])?;
    std::fs::write(repo.join("README.md"), "# finyard w3 test repo\n").map_err(|e| format!("写入测试文件失败：{e}"))?;
    run_git(&repo, &["add", "README.md"])?;
    run_git(&repo, &["commit", "-m", "init"])?;
    run_git(&repo, &["worktree", "add", "-b", "feat/w3", &wt2.to_string_lossy()])?;
    Ok((repo, wt2))
}

/// 从核心协调事件流（`<home>/coord/events/*.jsonl`）找出最近一条 `need_opened` 的 `req_id`。
fn find_latest_need_req_id(home: &Path) -> Option<String> {
    let dir = home.join("coord").join("events");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    files.sort();
    for path in files.into_iter().rev() {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for line in text.lines().rev() {
            if line.contains("\"need_opened\"")
                && let Some(req) = extract_json_str(line, "req_id")
            {
                return Some(req);
            }
        }
    }
    None
}

/// 写入隔离 `finyard.workspaces/repos.json`，避免在虚拟屏无声探针中弹出系统原生 `NSOpenPanel`。
fn write_workspaces_repos(home: &Path, repos: &[&Path]) -> R {
    let ws_dir = home.join("data").join("finyard.workspaces");
    std::fs::create_dir_all(&ws_dir).map_err(|e| format!("创建 workspaces 数据目录失败：{e}"))?;
    let list: Vec<String> = repos.iter().map(|p| format!("\"{}\"", p.display())).collect();
    let body = format!("{{\"v\":1,\"repos\":[{}]}}", list.join(","));
    std::fs::write(ws_dir.join("repos.json"), body).map_err(|e| format!("写入 repos.json 失败：{e}"))?;
    Ok(())
}

/// 写入隔离 `agents.json`，注册 `fake-acp` 作为显式默认代理用于离线端到端验收。
fn write_fake_acp_config(home: &Path, fake_bin: &Path, state_dir: &Path) -> R {
    let acp_dir = home.join("data").join("finyard.acp");
    std::fs::create_dir_all(&acp_dir).map_err(|e| format!("创建 acp 数据目录失败：{e}"))?;
    std::fs::create_dir_all(state_dir).map_err(|e| format!("创建 fake-acp 状态目录失败：{e}"))?;
    let cfg = format!(
        r#"{{"default_backend":"demo-acp","agents":[{{"id":"demo-acp","name":"Demo ACP","command":"{}","args":["--fake-state","{}"]}}]}}"#,
        fake_bin.display(),
        state_dir.display()
    );
    std::fs::write(acp_dir.join("agents.json"), cfg).map_err(|e| format!("写入 agents.json 失败：{e}"))?;
    Ok(())
}

/// 独立端到端验证主对话流 `inline-all` 内联审批与左上红点同步扣减（0 抢焦点）。
fn verify_inline_needs(dist: &Path, exe: &Path, tmp: &Path) -> R {
    let Some(fake_bin) = find_fake_acp_bin(dist) else {
        return Err("找不到 fake-acp 二进制（请先构建 finyard-fake-acp）".into());
    };
    let home = tmp.join("home-inline-needs");
    let state_dir = tmp.join("fake-state-inline");
    let (repo, _) = init_test_git_worktrees(tmp, "inline")?;
    std::fs::create_dir_all(&home).map_err(|e| format!("创建 inline 临时目录失败：{e}"))?;
    write_workspaces_repos(&home, &[&repo])?;
    write_fake_acp_config(&home, &fake_bin, &state_dir)?;

    let mut s = Session::start(exe, &home, DEFAULT_WINSIZE, Duration::from_secs(90))?;
    s.quiet(true);
    let _ = s.wait_ready()?;
    let _ = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;

    // 1. 选中主工作区
    s.cmd(&format!(
        "wb_select_workspace {{\"repo_root\":\"{}\",\"wt_id\":\"wt-inline\",\"cwd\":\"{}\",\"branch\":\"main\"}}",
        repo.display(),
        repo.display()
    ))?;
    std::thread::sleep(Duration::from_millis(300));

    // 2. 在主舞台新开对话并发送 `fake:permit` 触发权限审批卡（等 finyard.acp 推送完 info 后再发，避免冷启动竞态）
    std::thread::sleep(Duration::from_millis(1200));
    s.cmd("invoke 2 wb-new-conv")?;
    std::thread::sleep(Duration::from_millis(700));
    s.cmd("invoke 2 send [\"fake:permit\"]")?;

    let deadline = Instant::now() + Duration::from_secs(25);
    let mut req_id = None;
    let mut saw_badge = false;
    while Instant::now() < deadline {
        let st = query_wb_state(&mut s)?;
        let pending = extract_json_u64(&st, "pending_needs").unwrap_or(0);
        if pending >= 1 {
            saw_badge = true;
            if let Some(id) = find_latest_need_req_id(&home) {
                req_id = Some(id);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    if !saw_badge {
        return Err("主对话流触发 fake:permit 后左上角待拍板红点未升至 >= 1".into());
    }
    let req_id = req_id.ok_or("未在核心协调事件流中找到 need_opened 的 req_id")?;

    // 3. 在主对话流内联一键审批（host.needs/answer）并验证左上红点实时扣减归零
    std::thread::sleep(Duration::from_millis(300));
    s.cmd(&format!("invoke 2 inline-need-answer [\"{req_id}\",0,\"\"]"))?;
    let clear_deadline = Instant::now() + Duration::from_secs(12);
    let mut last_pending = None;
    let mut cleared = false;
    while Instant::now() < clear_deadline {
        let st = query_wb_state(&mut s)?;
        last_pending = extract_json_u64(&st, "pending_needs");
        if last_pending == Some(0) {
            cleared = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    if !cleared {
        return Err(format!(
            "主对话流内联审批后左上角待拍板红点未扣减归零（req={req_id}, pending_needs={last_pending:?}）"
        ));
    }
    check_no_error_notices(&mut s, "inline-needs")?;
    let front = s.assert_no_focus_theft("inline-needs")?;
    s.quit()?;
    println!("[inline-needs] 主对话流内联权限审批（req={req_id}）与左上红点 1→0 同步扣减全通，前台={front}");
    Ok(())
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
    let (repo_term, wt_term_b) = init_test_git_worktrees(tmp, "term")?;
    write_workspaces_repos(&home, &[&repo_term])?;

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
            ("agents", "agent_manager", Some(5u64)),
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

    // 5. W3 按工作区隔离多标签终端：双工作区切换 + 目录自动切换 + 后台保活 + live_images <= 1 + 关闭前台命令确认框
    if want("canvas") {
        let (repo_a, wt_b) = (repo_term.clone(), wt_term_b.clone());

        // 切至工作区 A (main)
        s.cmd(&format!(
            "wb_select_workspace {{\"repo_root\":\"{}\",\"wt_id\":\"wt-a\",\"cwd\":\"{}\",\"branch\":\"main\"}}",
            repo_a.display(),
            repo_a.display()
        ))?;
        let ctx_a = query_wb_context(&mut s)?;
        assert_wb_contains(&ctx_a, "\"display_title\":\"repo-term · main\"", "ctx-a")?;

        // 展开底抽屉终端（工作区 A 第 1 个标签，槽位 100）
        s.cmd("wb_term bottom 0.36")?;
        let first_deadline = Instant::now() + Duration::from_secs(10);
        while s.canvas_samples().is_empty() {
            if Instant::now() >= first_deadline {
                let st_dbg = query_wb_state(&mut s).unwrap_or_default();
                let cm_dbg = query_wb_canvas_metrics(&mut s).unwrap_or_default();
                let err_dbg = s.stderr_lines();
                return Err(format!(
                    "finyard.term 10 秒内未收到首帧 CANVAS_FRAME；state={st_dbg}；metrics={cm_dbg}；stderr={err_dbg:?}"
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(450));
        let st_a1 = query_wb_state(&mut s)?;
        let slot_a1 = extract_json_u64(&st_a1, "active_term_slot").ok_or("未分配工作区 A 首个终端槽位")?;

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
        if last.live > 1 {
            return Err(format!("画布纹理泄漏：live={}（期望 <= 1），last={last:?}", last.live));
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

        // 在工作区 A 新建第 2 个同目录标签 -> 切换与纹理检查 live_images <= 1
        s.cmd("wb_term_tab new")?;
        std::thread::sleep(Duration::from_millis(550));
        let st_a2 = query_wb_state(&mut s)?;
        let slot_a2 = extract_json_u64(&st_a2, "active_term_slot").ok_or("未分配工作区 A 第 2 个终端槽位")?;
        if slot_a2 == slot_a1 {
            return Err(format!("新建同目录标签未分配新槽位：slot_a1={slot_a1}, slot_a2={slot_a2}"));
        }
        let cm_a2 = query_wb_canvas_metrics(&mut s)?;
        let live_a2 = extract_json_u64(&cm_a2, "live_images").unwrap_or(99);
        if live_a2 > 1 {
            return Err(format!("多标签开启后出现 GPU 纹理泄漏：{cm_a2}"));
        }

        // 切到工作区 B (feat/w3) -> 顶栏分支与终端组同步切换，工作区 A 标签后台保活，live_images <= 1
        let frames_before_b = s.canvas_samples().len();
        s.cmd(&format!(
            "wb_select_workspace {{\"repo_root\":\"{}\",\"wt_id\":\"wt-b\",\"cwd\":\"{}\",\"branch\":\"feat/w3\"}}",
            repo_a.display(),
            wt_b.display()
        ))?;
        let b_ready_deadline = Instant::now() + Duration::from_secs(8);
        while s.canvas_samples().len() <= frames_before_b {
            if Instant::now() >= b_ready_deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        std::thread::sleep(Duration::from_millis(500));
        let ctx_b = query_wb_context(&mut s)?;
        assert_wb_contains(&ctx_b, "\"display_title\":\"repo-term · feat/w3\"", "ctx-b")?;
        let st_b = query_wb_state(&mut s)?;
        let slot_b1 = extract_json_u64(&st_b, "active_term_slot").ok_or("切工作区 B 后未自动建立终端标签")?;
        if slot_b1 == slot_a1 || slot_b1 == slot_a2 {
            return Err(format!("工作区 B 未隔离出独立终端槽位：b1={slot_b1}, a=({slot_a1},{slot_a2})"));
        }
        assert_wb_contains(&st_b, &format!("{slot_a1}"), "keep-a1")?;
        assert_wb_contains(&st_b, &format!("{slot_a2}"), "keep-a2")?;
        let cm_b = query_wb_canvas_metrics(&mut s)?;
        let live_b = extract_json_u64(&cm_b, "live_images").unwrap_or(99);
        if live_b > 1 {
            return Err(format!("跨工作区切换终端后 GPU 纹理未释放：{cm_b}"));
        }

        // 在工作区 B 终端跑前台命令 `sleep 30`，以 marker 文件确定性同步命令已进入前台进程组，再验证 CloseCheck 确认框保护
        let marker = tmp.join("term-fg-started");
        let _ = std::fs::remove_file(&marker);
        s.cmd(&format!("wb_term_tab switch:{slot_b1}"))?;
        std::thread::sleep(Duration::from_millis(250));
        s.cmd(&format!("type touch '{}' && /bin/sleep 30", marker.display()))?;
        s.cmd("key enter")?;
        let fg_deadline = Instant::now() + Duration::from_secs(8);
        while !marker.exists() {
            if Instant::now() >= fg_deadline {
                // 若首次输入赶在 zsh 刚初始化时被吞，补发一次确保进入前台
                s.cmd(&format!("type touch '{}' && /bin/sleep 30", marker.display()))?;
                s.cmd("key enter")?;
                std::thread::sleep(Duration::from_millis(800));
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        std::thread::sleep(Duration::from_millis(250));
        s.cmd(&format!("wb_term_tab close:{slot_b1}"))?;
        let cf_deadline = Instant::now() + Duration::from_secs(5);
        let mut cf_key = None;
        while Instant::now() < cf_deadline {
            let lines = s.cmd(&format!("confirm {slot_b1}"))?;
            if let Some(line) = lines.iter().find(|l| l.contains(" open "))
                && let Some(rest) = line.split("key=").nth(1)
            {
                let k: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = k.parse::<i32>() {
                    cf_key = Some(n);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let cf_key = cf_key.ok_or("关闭运行前台命令的终端标签未触发 CloseCheck 确认框保护")?;
        // 点第 0 个按钮（强行关闭）干净收掉工作区 B 的测试标签
        s.cmd(&format!("cfanswer {cf_key} 0"))?;
        std::thread::sleep(Duration::from_millis(300));

        // 切回工作区 A -> 恢复原有标签组，再测底抽屉→右分屏→收起保活与 live_images == 0
        s.cmd(&format!(
            "wb_select_workspace {{\"repo_root\":\"{}\",\"wt_id\":\"wt-a\",\"cwd\":\"{}\",\"branch\":\"main\"}}",
            repo_a.display(),
            repo_a.display()
        ))?;
        s.cmd("wb_term bottom 0.36")?;
        std::thread::sleep(Duration::from_millis(300));
        let (bw, bh) = query_content(&mut s, slot_a2)?;
        s.cmd("wb_term right 0.40")?;
        std::thread::sleep(Duration::from_millis(250));
        let (rw, rh) = query_content(&mut s, slot_a2)?;
        if rw >= bw || rh <= bh {
            return Err(format!("终端底抽屉→右分屏尺寸未正确变化：bottom={bw}×{bh} right={rw}×{rh}"));
        }

        // 收起终端：隐藏释放 GPU 纹理（live_images == 0）但不杀死后台 PTY
        s.cmd("wb_term collapsed")?;
        std::thread::sleep(Duration::from_millis(200));
        let st_term_off = query_wb_state(&mut s)?;
        assert_wb_contains(&st_term_off, "\"terminal_dock\":\"collapsed\"", "term-collapse")?;
        assert_wb_contains(&st_term_off, &format!("{slot_a1}"), "term-keep-collapsed")?;
        let cm_off = query_wb_canvas_metrics(&mut s)?;
        if extract_json_u64(&cm_off, "live_images") != Some(0) {
            return Err(format!("终端收起后应释放全部 GPU 纹理：{cm_off}"));
        }

        let st_after = parse_status(&s.cmd("status")?);
        if st_after.get("finyard.ssh").map(|(st, _)| st.as_str()) != Some("running") {
            return Err(format!("finyard.ssh 未保持 running：{:?}", st_after.get("finyard.ssh")));
        }
        check_no_error_notices(&mut s, "canvas")?;
        println!(
            "[canvas:dock] 双工作区切换(A:{slot_a1},{slot_a2} ↔ B:{slot_b1}) + 前台命令关闭确认(key={cf_key}) + 底抽屉({bw}×{bh})→右分屏({rw}×{rh})→收起保活(live_images=0)全通，前台={}",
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

    // 附加独立验证旧版 v1 layout.json 平滑迁移、主对话流 inline-all 内联审批与 W4 代理管理/空闲回收热生效
    if want("layout") {
        verify_v1_migration(&exe, tmp)?;
    }
    if want("decl") {
        verify_inline_needs(dist, &exe, tmp)?;
    }
    if run_all || scope == "agents" || scope == "decl" {
        verify_agent_manager_and_idle_policy(dist, &exe, tmp)?;
    }

    let (front1_pid, front1_name) = cg::frontmost_app()?;
    println!("退出后前台应用：{front1_name}(pid={front1_pid})，全程零抢焦点");
    Ok(())
}

/// W4 端到端验证「代理管理」面板热重载闭环与「设置 → 常规与回收」空闲回收热生效（0 抢焦点）。
fn verify_agent_manager_and_idle_policy(dist: &Path, exe: &Path, tmp: &Path) -> R {
    let Some(fake_bin) = find_fake_acp_bin(dist) else {
        return Err("找不到 fake-acp 二进制（请先构建 finyard-fake-acp）".into());
    };
    let home = tmp.join("home-w4-agents");
    let state_dir = tmp.join("fake-state-w4-agents");
    std::fs::create_dir_all(&home).map_err(|e| format!("创建 w4-agents 临时目录失败：{e}"))?;
    std::fs::create_dir_all(&state_dir).map_err(|e| format!("创建 fake-state 临时目录失败：{e}"))?;

    let mut s = Session::start(exe, &home, DEFAULT_WINSIZE, Duration::from_secs(90))?;
    s.quiet(true);
    let _ = s.wait_ready()?;
    let _ = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;

    // 1. 初始空态严格无默认代理
    let st0 = query_wb_state(&mut s)?;
    assert_wb_contains(&st0, "\"default_backend\":null", "w4-agents-init")?;

    // 2. 切入「代理管理」（SLOT_AGENTS = 5）并触发纯离线本机 PATH 探测（绝不联网）
    s.cmd("wb_view agents")?;
    std::thread::sleep(Duration::from_millis(500));
    let (aw, ah) = query_content(&mut s, 5)?;
    if aw < 300 || ah < 300 {
        return Err(format!("代理管理面板(槽位 5)渲染区域异常：{aw}×{ah}"));
    }
    s.cmd("invoke 5 ag-refresh-local []")?;
    std::thread::sleep(Duration::from_millis(700));
    let reg_cache = home.join("data").join("finyard.acp").join("registry-cache.json");
    if reg_cache.exists() {
        return Err("离线 refresh_catalog(false) 不应联网写入 registry-cache.json".into());
    }
    check_no_error_notices(&mut s, "w4-agents-refresh-local")?;

    // 3. 新增自定义代理（指向 fake-acp）并设为默认 -> 校验顶栏 default_backend 实时联动 + agents.json 原子落盘
    let args_str = format!("--fake-state {}", state_dir.display());
    let submit_payload = format!(
        r#"["w4-custom","W4 Custom ACP","{}","{}","","W4_DEMO_KEY=secret_value_not_exposed"]"#,
        json_escape(&fake_bin.display().to_string()),
        json_escape(&args_str),
    );
    s.cmd(&format!("invoke 5 ag-form-submit {submit_payload}"))?;
    let agents_path = home.join("data").join("finyard.acp").join("agents.json");
    let add_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < add_deadline {
        if let Ok(raw) = std::fs::read_to_string(&agents_path)
            && raw.contains("\"w4-custom\"")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let raw_after_add = std::fs::read_to_string(&agents_path).map_err(|e| format!("新增自定义代理后未生成 agents.json：{e}"))?;
    if !raw_after_add.contains("\"w4-custom\"") || !raw_after_add.contains("\"W4_DEMO_KEY\"") {
        return Err(format!("agents.json 缺少新增自定义代理条目：{raw_after_add}"));
    }

    s.cmd("invoke 5 ag-set-default [\"w4-custom\"]")?;
    let def_deadline = Instant::now() + Duration::from_secs(10);
    let mut synced_default = false;
    while Instant::now() < def_deadline {
        let st = query_wb_state(&mut s)?;
        if st.contains("\"default_backend\":\"w4-custom\"") {
            synced_default = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if !synced_default {
        let st = query_wb_state(&mut s).unwrap_or_default();
        return Err(format!("设为默认代理后顶栏未实时热同步为 w4-custom：{st}"));
    }
    let raw_after_def = std::fs::read_to_string(&agents_path).map_err(|e| format!("读 agents.json 失败：{e}"))?;
    if !raw_after_def.contains("\"default_backend\": \"w4-custom\"") && !raw_after_def.contains("\"default_backend\":\"w4-custom\"") {
        return Err(format!("agents.json 未落盘 default_backend=w4-custom：{raw_after_def}"));
    }

    // 4. 删除该自定义代理（过模态确认框）-> 自动清空默认并实时回到未设默认代理
    s.cmd("invoke 5 ag-remove-custom [\"w4-custom\"]")?;
    let cf_deadline = Instant::now() + Duration::from_secs(6);
    let mut cf_key = None;
    while Instant::now() < cf_deadline {
        let lines = s.cmd("confirm 5")?;
        if let Some(line) = lines.iter().find(|l| l.contains(" open "))
            && let Some(rest) = line.split("key=").nth(1)
        {
            let k: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = k.parse::<i32>() {
                cf_key = Some(n);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let cf_key = cf_key.ok_or("删除自定义代理未弹出模态确认框")?;
    s.cmd(&format!("cfanswer {cf_key} 0"))?;

    let clear_deadline = Instant::now() + Duration::from_secs(10);
    let mut cleared_default = false;
    while Instant::now() < clear_deadline {
        let st = query_wb_state(&mut s)?;
        if st.contains("\"default_backend\":null") {
            cleared_default = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if !cleared_default {
        let st = query_wb_state(&mut s).unwrap_or_default();
        return Err(format!("删除当前默认自定义代理后顶栏未自动清空回 null：{st}"));
    }
    let raw_after_rm = std::fs::read_to_string(&agents_path).map_err(|e| format!("读 agents.json 失败：{e}"))?;
    if raw_after_rm.contains("\"w4-custom\"") || raw_after_rm.contains("\"default_backend\"") {
        return Err(format!("删除自定义代理后 agents.json 仍有残留：{raw_after_rm}"));
    }

    // 5. 设置 → 常规与回收：切换空闲回收档位为 30 分钟（1800s），核验通过 finyard.acp set_policy 热生效并持久化至 acp.json
    s.cmd("wb_view settings:general")?;
    if s.cmd("wb_idle 0").is_ok() {
        return Err("空闲回收不应允许 0（永不停）档位".into());
    }
    s.cmd("wb_idle 1800")?;
    let acp_json = home.join("data").join("finyard.acp").join("acp.json");
    let idle_deadline = Instant::now() + Duration::from_secs(10);
    let mut idle_persisted = false;
    while Instant::now() < idle_deadline {
        if let Ok(raw) = std::fs::read_to_string(&acp_json)
            && (raw.contains("\"idle_stop_secs\":1800") || raw.contains("\"idle_stop_secs\": 1800"))
        {
            idle_persisted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if !idle_persisted {
        let raw = std::fs::read_to_string(&acp_json).unwrap_or_default();
        return Err(format!("切换空闲回收档位 30 分钟未热生效并写入 acp.json：{raw}"));
    }
    let st_idle = query_wb_state(&mut s)?;
    assert_wb_contains(&st_idle, "\"idle_stop_secs\":1800", "w4-idle-policy")?;

    check_no_error_notices(&mut s, "w4-agents")?;
    let front = s.assert_no_focus_theft("w4-agents")?;
    s.quit()?;
    println!("[agents+idle] 代理管理全链路（离线探测→新增自定义→设默认实时热同步→确认删除自动清空）+ 空闲回收 30m 落盘 acp.json 全通，前台={front}");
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

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn write_offline_registry_cache_for_capture(home: &Path) -> R {
    let acp_dir = home.join("data").join("finyard.acp");
    std::fs::create_dir_all(&acp_dir).map_err(|e| format!("创建 acp 目录失败：{e}"))?;
    let plat = if cfg!(target_arch = "aarch64") { "darwin-aarch64" } else { "darwin-x86_64" };
    let cache = format!(
        r#"{{"fetched_at":1766979000,"url":"https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json","registry":{{"version":"1.0.0","agents":[{{"id":"codex-acp","name":"Codex ACP","version":"1.2.0","description":"OpenAI Codex 官方 ACP 适配器（带 SHA-256 校验）","distribution":{{"binary":{{"{plat}":{{"archive":"https://cdn.agentclientprotocol.com/packages/codex-acp-1.2.0.tar.gz","cmd":"./codex-acp","sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}}}}}}}},{{"id":"goose","name":"Goose","version":"1.0.4","description":"开源编程代理 Goose 的官方 ACP 适配器","distribution":{{"binary":{{"{plat}":{{"archive":"https://cdn.agentclientprotocol.com/packages/goose-1.0.4.tar.gz","cmd":"./goose"}}}}}}}}]}}}}"#
    );
    std::fs::write(acp_dir.join("registry-cache.json"), cache).map_err(|e| format!("写入离线注册表缓存失败：{e}"))?;
    Ok(())
}

fn capture_screenshots(dist: &Path, tmp: &Path, out_dir: &Path) -> R {
    let exe = dist.join("finyard");
    if !exe.is_file() {
        return Err(format!("找不到主程序：{}", exe.display()));
    }
    let fake_bin = find_fake_acp_bin(dist).ok_or("截图模式需要 fake-acp（请先构建 finyard-fake-acp）")?;
    let home = tmp.join("home-capture");
    let state_dir = tmp.join("fake-state-capture");
    let (repo, wt2) = init_test_git_worktrees(tmp, "demo")?;
    std::fs::create_dir_all(&home).map_err(|e| format!("创建临时 FINYARD_HOME 失败：{e}"))?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("创建截图输出目录失败：{e}"))?;
    write_workspaces_repos(&home, &[&repo])?;
    write_offline_registry_cache_for_capture(&home)?;
    // 初始写入一条自定义代理（带环境变量键）但不设 default_backend，便于首张截图完整展现未设默认提示与四分组
    let acp_dir = home.join("data").join("finyard.acp");
    std::fs::create_dir_all(&acp_dir).map_err(|e| format!("创建 acp 数据目录失败：{e}"))?;
    std::fs::create_dir_all(&state_dir).map_err(|e| format!("创建 fake-acp 状态目录失败：{e}"))?;
    let init_agents = format!(
        r#"{{"agents":[{{"id":"demo-acp","name":"Demo ACP","command":"{}","args":["--fake-state","{}"],"env":{{"DEMO_API_TOKEN":"hidden-secret"}}}}]}}"#,
        json_escape(&fake_bin.display().to_string()),
        json_escape(&state_dir.display().to_string()),
    );
    std::fs::write(acp_dir.join("agents.json"), init_agents).map_err(|e| format!("写入初始 agents.json 失败：{e}"))?;

    let mut s = Session::start(&exe, &home, DEFAULT_WINSIZE, Duration::from_secs(120))?;
    s.quiet(true);
    let (w, h) = s.wait_ready()?;
    let win_id = wait_window_id(s.pid(), Duration::from_secs(5))?;
    let _ = wait_builtin_plugins(&mut s, Duration::from_secs(20))?;
    println!(
        "[capture] 窗口就绪 {w:.0}×{h:.0}，win_id={win_id}，前台={}",
        s.assert_no_focus_theft("cap-ready")?
    );
    std::thread::sleep(Duration::from_millis(600));

    // 1. 浅色：「代理管理」完整面板（本机探测 / 官方注册表 / 本地自定义 / 置底 freehand，尚未设默认代理）
    let prefix = std::env::var("FINYARD_CAPTURE_PREFIX")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "finyard-workbench".into());
    s.cmd("theme light")?;
    s.cmd("wb_term collapsed")?;
    s.cmd("wb_view agents")?;
    // 等待登录 shell PATH 探测落定后刷新一次目录，确保状态栏显示「登录 PATH 已就绪」
    std::thread::sleep(Duration::from_millis(1800));
    s.cmd("invoke 5 ag-refresh-local []")?;
    std::thread::sleep(Duration::from_millis(1200));
    s.cmd("redraw")?;
    std::thread::sleep(Duration::from_millis(250));
    capture_window_png(win_id, &out_dir.join(format!("{prefix}-agents-light.png")))?;
    let _ = s.assert_no_focus_theft("cap-agents-light")?;

    // 2. 深色：「代理管理」面板 + 设为默认代理后顶栏即时热联动（代理: demo-acp）
    s.cmd("invoke 5 ag-set-default [\"demo-acp\"]")?;
    let def_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < def_deadline {
        let st = query_wb_state(&mut s)?;
        if st.contains("\"default_backend\":\"demo-acp\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    s.cmd("theme dark")?;
    std::thread::sleep(Duration::from_millis(700));
    s.cmd("redraw")?;
    std::thread::sleep(Duration::from_millis(250));
    capture_window_png(win_id, &out_dir.join(format!("{prefix}-agents-dark.png")))?;
    let _ = s.assert_no_focus_theft("cap-agents-dark")?;

    // 3. 终态完整工作台（浅色：左侧紧凑树 + 右侧主对话流 + 同目录底部终端抽屉）
    s.cmd("theme light")?;
    s.cmd("wb_view chat")?;
    s.cmd(&format!(
        "wb_select_workspace {{\"repo_root\":\"{}\",\"wt_id\":\"wt-demo-w3\",\"cwd\":\"{}\",\"branch\":\"feat/w3\"}}",
        repo.display(),
        wt2.display()
    ))?;
    std::thread::sleep(Duration::from_millis(800));
    s.cmd("invoke 2 wb-new-conv")?;
    std::thread::sleep(Duration::from_millis(600));
    s.cmd("invoke 2 send [\"请总结 finyard 固定工作台架构与多代理协同能力\"]")?;
    // 等待 fake-acp 冷启动完成首轮回复（约 5–12s）
    let convs_dir = home.join("data").join("finyard.acp").join("convs");
    let reply_deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < reply_deadline {
        let done = std::fs::read_dir(&convs_dir).ok().into_iter().flatten().flatten().any(|e| {
            std::fs::read_to_string(e.path())
                .map(|raw| raw.contains("\"kind\":\"turn_end\""))
                .unwrap_or(false)
        });
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_millis(500));

    s.cmd("wb_term bottom 0.36")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.canvas_samples().is_empty() {
        if Instant::now() >= deadline {
            return Err("截图模式等待终端首帧超时".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(700));
    let done_marker = tmp.join("cap-wb-term-done");
    let _ = std::fs::remove_file(&done_marker);
    s.cmd(&format!(
        "type pwd && git branch --show-current && echo 'finyard 固定工作台 · 人机隔离同目录终端' && touch '{}'",
        done_marker.display()
    ))?;
    s.cmd("key enter")?;
    let wait_done = Instant::now() + Duration::from_secs(8);
    while !done_marker.exists() && Instant::now() < wait_done {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(450));
    s.cmd("redraw")?;
    std::thread::sleep(Duration::from_millis(250));
    capture_window_png(win_id, &out_dir.join(format!("{prefix}-final-workbench.png")))?;
    let _ = s.assert_no_focus_theft("cap-final-workbench")?;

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
