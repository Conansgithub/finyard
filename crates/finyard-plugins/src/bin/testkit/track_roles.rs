//! 跟住插件的后代的测试角色。
//! - `forker`：用小库。回调（参数是 JSON 数组）在另一个线程上做，主循环照常回 `ping`。
//!   起的每个要跟的进程都写进数据目录的 `answers`，一行「<种类> <进程号> <唯一编号>」，检查拿它对表。
//!   调 `reap` 的结果写到标准错误：`REAP <结果>`；每个回调做完写 `DONE <回调名>`。回调：
//!   - `four [n]`：先验 1b 的四种写法各 n 次（setsid 后长跑、两次 fork、`( cmd & )`、`nohup cmd &`），种类是 `s1` 到 `s4`。
//!   - `late [n, pre, pause]`：`bash -c '<睡的> & echo $!'` n 次（子进程 fork 完马上退出）；pre、pause 见代码。
//!   - `detach [n]`：写法 1 起 n 个。
//!   - `regroup`：子进程 R 活着，它的孩子 G 自己一个组。种类 `regroup`（G）、`regroup-parent`（R）。
//!   - `reapcall`：子进程 A 起一个脱离的 B（setsid），杀掉 A，调 `host.procs reap`（A 的号和编号）。种类 `A`、`B`。
//!   - `group`：A 自己一个组，A 的孩子 B；插件另起一个 S 加进 A 的组；调 `reap`（A）。种类 `A`、`B`、`S`。
//!   - `reap [pid, uid]`：照给的调 `host.procs reap`。
//!   - `cost [秒, 每秒几个]`：照这个速度起 `/usr/bin/true`，随起随收；做完写 `COST 起了 <个数> 个`。
//! - `forker-r <写法>`：上面那些要的中间进程。
//! - `forker-sleep`：被跟的「后台进程」，睡 180 秒。命令行带着测试标记，查残留找得到。
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Sender};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn exe() -> std::path::PathBuf {
    std::env::current_exe().unwrap()
}

/// 测试标记（第一个参数是角色，后面的原样带下去）。
fn tag() -> Vec<String> {
    std::env::args().skip(2).collect()
}

fn sleeper() -> Command {
    let mut c = Command::new(exe());
    c.arg("forker-sleep")
        .args(tag())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

fn answer(kind: &str, pid: i32) {
    let uid = finyard_plugin::proc_uid(pid as u32).unwrap_or(0);
    let d = std::env::var_os("FINYARD_DATA_DIR").expect("没有数据目录");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::path::Path::new(&d).join("answers"))
        .unwrap();
    let _ = writeln!(f, "{kind} {pid} {uid}");
}

/// 起一个 `forker-r <写法>`，读它写在标准输出的进程号（一行一个）。`wait`：等它退出。
fn r(how: &str, wait: bool) -> (std::process::Child, Vec<i32>) {
    let mut c = Command::new(exe())
        .arg("forker-r")
        .arg(how)
        .args(tag())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(c.stdout.take().unwrap());
    let mut pids = vec![];
    let mut line = String::new();
    while out.read_line(&mut line).is_ok_and(|n| n > 0) {
        if let Ok(p) = line.trim().parse() {
            pids.push(p);
        }
        if line.trim() == "end" {
            break;
        }
        line.clear();
    }
    if wait {
        let _ = c.wait();
    }
    (c, pids)
}

fn reap(tx: &Sender, pid: i64, uid: u64) {
    let r = tx.call("host.procs", "reap", json!({"pid": pid, "uid": uid}));
    eprintln!("REAP {r:?}");
}

fn n(args: &[Value], i: usize, d: u64) -> u64 {
    args.get(i).and_then(Value::as_u64).unwrap_or(d)
}

fn work(tx: Sender, name: String, args: Vec<Value>) {
    match name.as_str() {
        "four" => {
            for s in 1..=4 {
                for _ in 0..n(&args, 0, 20) {
                    let (_, g) = r(&format!("s{s}"), true);
                    if let Some(&g) = g.first() {
                        answer(&format!("s{s}"), g);
                    }
                }
            }
        }
        "late" => {
            // 钩子那两种：sh 先睡 pre 毫秒再起（让跟的线程先认出 sh），每次之间隔 pause 毫秒（钩子压着时不连成一片）
            let (pre, pause) = (n(&args, 1, 0), n(&args, 2, 0));
            let pre = if pre > 0 { format!("sleep {}; ", pre as f64 / 1000.0) } else { String::new() };
            for _ in 0..n(&args, 0, 100) {
                std::thread::sleep(Duration::from_millis(pause));
                let script = format!("{pre}{} forker-sleep {} >/dev/null 2>&1 & echo $!", exe().display(), tag().join(" "));
                // 直接用 bash：/bin/sh 是个转手的，起来就 exec 成 bash，进程版本号多换一次（钩子那两种要的是「父亲刚记下就退」）
                if let Ok(o) = Command::new("/bin/bash").arg("-c").arg(script).stdin(Stdio::null()).output()
                    && let Ok(p) = String::from_utf8_lossy(&o.stdout).trim().parse()
                {
                    answer("late", p);
                }
            }
        }
        "detach" => {
            for _ in 0..n(&args, 0, 1) {
                let (_, g) = r("s1", true);
                if let Some(&g) = g.first() {
                    answer("detach", g);
                }
            }
        }
        "regroup" => {
            let (c, g) = r("regroup", false);
            answer("regroup-parent", c.id() as i32);
            answer("regroup", g[0]);
            std::mem::forget(c);
        }
        "reapcall" => {
            let (mut a, b) = r("holdb", false);
            let apid = a.id() as i32;
            let auid = finyard_plugin::proc_uid(apid as u32).unwrap_or(0);
            answer("A", apid);
            answer("B", b[0]);
            let _ = a.kill();
            let _ = a.wait();
            std::thread::sleep(Duration::from_millis(n(&args, 0, 100)));
            reap(&tx, apid as i64, auid);
        }
        "group" => {
            let (a, b) = r("grouplead", false);
            let apid = a.id() as i32;
            let mut s = sleeper();
            // SAFETY: fork 之后 exec 之前只调 setpgid。
            unsafe {
                s.pre_exec(move || {
                    if libc::setpgid(0, apid) < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            let s = s.spawn().unwrap();
            answer("A", apid);
            answer("B", b[0]);
            answer("S", s.id() as i32);
            let auid = finyard_plugin::proc_uid(apid as u32).unwrap_or(0);
            std::mem::forget((a, s));
            reap(&tx, apid as i64, auid);
        }
        "reap" => reap(&tx, args.first().and_then(Value::as_i64).unwrap_or(0), n(&args, 1, 0)),
        "cost" => {
            let (secs, rate) = (n(&args, 0, 5), n(&args, 1, 800).max(1));
            let gap = Duration::from_micros(1_000_000 / rate);
            let end = Instant::now() + Duration::from_secs(secs);
            let mut next = Instant::now();
            let (mut kids, mut n) = (vec![], 0);
            while Instant::now() < end {
                if let Ok(c) = Command::new("/usr/bin/true").stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                    kids.push(c);
                    n += 1;
                }
                // 像一般的程序那样及时收（不攒一堆僵尸）
                kids.retain_mut(|k| k.try_wait().ok().flatten().is_none());
                next += gap;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
            for mut k in kids {
                let _ = k.wait();
            }
            eprintln!("COST 起了 {n} 个");
        }
        _ => {}
    }
    eprintln!("DONE {name}");
}

pub fn forker() {
    let names = ["four", "late", "detach", "regroup", "reapcall", "group", "reap", "cost"];
    let mut app = App::new(());
    for name in names {
        app = app.on(name, move |_, cx, _, args| {
            let tx: Sender = Sender::clone(cx);
            let args = args.to_vec();
            std::thread::spawn(move || work(tx, name.to_string(), args));
            Ok(())
        });
    }
    app.run();
}

/// 中间进程：照写法做事，把要跟的进程号写到标准输出，最后写 `end`。
pub fn r_side(how: &str) {
    let say = |p: i32| {
        println!("{p}");
        let _ = std::io::stdout().flush();
    };
    let end = || {
        println!("end");
        let _ = std::io::stdout().flush();
    };
    let sleep_exec = || -> ! {
        let e = sleeper().exec();
        eprintln!("exec 失败：{e}");
        unsafe { libc::_exit(1) }
    };
    // SAFETY: fork 之后的子进程只调 setsid、setpgid、getpid、write，然后 exec。
    unsafe {
        match how {
            // 1：子进程 setsid 后长跑，父进程后退出
            "s1" => {
                let c = libc::fork();
                if c == 0 {
                    libc::setsid();
                    sleep_exec();
                }
                say(c);
                end();
            }
            // 2：两次 fork，中间那个马上退出
            "s2" => {
                let (rd, wr) = {
                    let mut p = [0; 2];
                    libc::pipe(p.as_mut_ptr());
                    (p[0], p[1])
                };
                let c1 = libc::fork();
                if c1 == 0 {
                    if libc::fork() == 0 {
                        libc::setsid();
                        let me = libc::getpid();
                        libc::write(wr, (&me as *const i32).cast(), 4);
                        sleep_exec();
                    }
                    libc::_exit(0);
                }
                libc::waitpid(c1, std::ptr::null_mut(), 0);
                let mut g = 0i32;
                libc::read(rd, (&mut g as *mut i32).cast(), 4);
                say(g);
                end();
            }
            // 3：sh 的 `( cmd & )`；4：`nohup cmd &` 之后 sh 退出
            "s3" | "s4" => {
                let cmd = format!("{} forker-sleep {}", exe().display(), tag().join(" "));
                let script = if how == "s3" {
                    format!("( /bin/sh -c 'printf \"%d\\n\" $$; exec {cmd} >/dev/null 2>&1' & )")
                } else {
                    format!("exec 3>&1; nohup /bin/sh -c 'printf \"%d\\n\" $$ >&3; exec 3>&-; exec {cmd}' >/dev/null 2>&1 &")
                };
                let o = Command::new("/bin/sh").arg("-c").arg(script).stdin(Stdio::null()).output();
                if let Ok(o) = o
                    && let Ok(p) = String::from_utf8_lossy(&o.stdout).trim().parse()
                {
                    say(p);
                }
                end();
            }
            // 它活着，它的孩子自己一个组
            "regroup" => {
                let c = libc::fork();
                if c == 0 {
                    libc::setpgid(0, 0);
                    sleep_exec();
                }
                say(c);
                end();
                std::thread::sleep(Duration::from_secs(180));
            }
            // 起一个 setsid 的 B，自己一直睡（插件来杀它）
            "holdb" => {
                let c = libc::fork();
                if c == 0 {
                    libc::setsid();
                    sleep_exec();
                }
                say(c);
                end();
                std::thread::sleep(Duration::from_secs(180));
            }
            // 自己一个组，孩子 B 留在这个组里
            "grouplead" => {
                libc::setpgid(0, 0);
                let c = libc::fork();
                if c == 0 {
                    sleep_exec();
                }
                say(c);
                end();
                std::thread::sleep(Duration::from_secs(180));
            }
            _ => {}
        }
    }
}

pub fn sleep_role() {
    std::thread::sleep(Duration::from_secs(180));
}
