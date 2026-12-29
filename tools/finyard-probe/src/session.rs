//! GPUI 探针会话管理：在虚拟屏零抢焦点模式下启动 `finyard`，经 `FINYARD_CONTROL=1`
//! 标准输入/输出收发控制命令，并从标准错误实时采集 `FINYARD_CANVAS_TRACE=1` 画布指标。
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 从 `FINYARD_CANVAS_TRACE=1` 标准错误行解析出的单帧画布遥测数据。
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct CanvasSample {
    pub view: u64,
    pub key: String,
    pub seq: u64,
    pub latency_us: u64,
    pub created: u64,
    pub dropped: u64,
    pub live: u64,
    pub reallocs: u64,
    pub size: String,
}

fn parse_canvas_sample(line: &str) -> Option<CanvasSample> {
    let rest = line.strip_prefix("CANVAS_FRAME ")?;
    let mut view = 0u64;
    let mut key = String::new();
    let mut seq = 0u64;
    let mut latency_us = 0u64;
    let mut created = 0u64;
    let mut dropped = 0u64;
    let mut live = 0u64;
    let mut reallocs = 0u64;
    let mut size = String::new();
    for tok in rest.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            match k {
                "view" => view = v.parse().ok()?,
                "key" => key = v.to_string(),
                "seq" => seq = v.parse().ok()?,
                "us" => latency_us = v.parse().ok()?,
                "created" => created = v.parse().ok()?,
                "dropped" => dropped = v.parse().ok()?,
                "live" => live = v.parse().ok()?,
                "reallocs" => reallocs = v.parse().ok()?,
                "size" => size = v.to_string(),
                _ => {}
            }
        }
    }
    Some(CanvasSample {
        view,
        key,
        seq,
        latency_us,
        created,
        dropped,
        live,
        reallocs,
        size,
    })
}

pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    canvas_samples: Arc<Mutex<Vec<CanvasSample>>>,
    stderr_errors: Arc<Mutex<Vec<String>>>,
    deadline: Instant,
    quiet: bool,
}

impl Session {
    pub fn start(exe: &Path, home: &Path, default_winsize: &str, limit: Duration) -> Result<Session, String> {
        let display = crate::cg::test_display();
        let winsize = std::env::var("FINYARD_PROBE_WINSIZE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_winsize.to_string());
        let mut child = Command::new(exe)
            .env("FINYARD_HOME", home)
            .env("FINYARD_TEST_DISPLAY", &display)
            .env("FINYARD_PROBE_WINSIZE", &winsize)
            .env("FINYARD_CONTROL", "1")
            .env("FINYARD_CANVAS_TRACE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("启动 finyard 失败（{}）：{e}", exe.display()))?;
        println!("已启动 finyard，pid={}，display={}，size={}", child.id(), display, winsize);

        let stdout = child.stdout.take().ok_or("缺少标准输出")?;
        let stderr = child.stderr.take().ok_or("缺少标准错误")?;

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        let canvas_samples = Arc::new(Mutex::new(Vec::new()));
        let stderr_errors = Arc::new(Mutex::new(Vec::new()));
        let cs = canvas_samples.clone();
        let se = stderr_errors.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if let Some(sample) = parse_canvas_sample(&line) {
                    cs.lock().unwrap_or_else(|e| e.into_inner()).push(sample);
                } else if !line.trim().is_empty() {
                    se.lock().unwrap_or_else(|e| e.into_inner()).push(line);
                }
            }
        });

        Ok(Session {
            stdin: child.stdin.take(),
            child,
            lines: rx,
            canvas_samples,
            stderr_errors,
            deadline: Instant::now() + limit,
            quiet: false,
        })
    }

    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    pub fn quiet(&mut self, q: bool) {
        self.quiet = q;
    }

    /// 校验当前前台应用不是被测 `finyard` 进程，保证虚拟屏零抢焦点。
    pub fn assert_no_focus_theft(&self, checkpoint: &str) -> Result<String, String> {
        let (front_pid, front_name) = crate::cg::frontmost_app()?;
        if front_pid == self.pid() {
            return Err(format!("检查点 [{checkpoint}] 发生抢焦点：前台进程变为 finyard (pid={front_pid})"));
        }
        Ok(format!("{front_name}(pid={front_pid})"))
    }

    fn next_line(&mut self) -> Result<String, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("达到会话总时限".into());
        }
        match self.lines.recv_timeout(left) {
            Ok(l) => Ok(l),
            Err(RecvTimeoutError::Timeout) => Err("达到会话总时限".into()),
            Err(RecvTimeoutError::Disconnected) => Err("finyard 标准输出已关闭（进程提前退出）".into()),
        }
    }

    /// 等待 GPUI 窗口创建完成且控制通道开始响应。
    pub fn wait_ready(&mut self) -> Result<(f64, f64), String> {
        let out = self.cmd("winsize")?;
        let line = out
            .iter()
            .find(|l| l.starts_with("WINSIZE "))
            .ok_or_else(|| format!("winsize 未返回 WINSIZE 行：{out:?}"))?;
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(format!("WINSIZE 格式异常：{line}"));
        }
        let w = parts[1].parse::<f64>().map_err(|_| format!("WINSIZE 宽度异常：{line}"))?;
        let h = parts[2].parse::<f64>().map_err(|_| format!("WINSIZE 高度异常：{line}"))?;
        Ok((w, h))
    }

    /// 发送一条控制命令，收集到 `OK <cmd>` 为止；收到 `ERR` 则返回错误。
    pub fn cmd(&mut self, c: &str) -> Result<Vec<String>, String> {
        if !self.quiet {
            println!("> {c}");
        }
        let stdin = self.stdin.as_mut().ok_or("标准输入已关闭")?;
        writeln!(stdin, "{c}").and_then(|_| stdin.flush()).map_err(|e| format!("写入命令失败：{e}"))?;
        let mut out = Vec::new();
        let ok_line = format!("OK {c}");
        let err_prefix = format!("ERR {c}");
        loop {
            let l = self.next_line()?;
            if !self.quiet {
                println!("< {l}");
            }
            if l == ok_line {
                return Ok(out);
            }
            if l.starts_with(&err_prefix) {
                return Err(format!("命令返回错误：{l}"));
            }
            out.push(l);
        }
    }

    pub fn canvas_samples(&self) -> Vec<CanvasSample> {
        self.canvas_samples.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn stderr_lines(&self) -> Vec<String> {
        self.stderr_errors.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 发送 `quit` 并等待进程正常退出（退出码必须为 0）。
    pub fn quit(&mut self) -> Result<(), String> {
        if !self.quiet {
            println!("> quit");
        }
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "quit");
            let _ = stdin.flush();
        }
        let wait_until = (Instant::now() + Duration::from_secs(12)).min(self.deadline);
        loop {
            if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
                if status.success() {
                    return Ok(());
                }
                return Err(format!("finyard 退出码非 0：{status}"));
            }
            if Instant::now() >= wait_until {
                return Err("等待 finyard 正常退出超时".into());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
