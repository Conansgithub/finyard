//! SSH 插件集成检查（不开窗口）。
//!
//! 都标了 `ignore`，跑法见 `scripts/ssh.sh`：先起本机的测试服务器（`scripts/test-sshd.sh up`），一项一项跑，每项跑完按标记查残留。
//! 原始输出写到 `evidence/step1/ssh-<项>.txt`。
//! 插件是带 `testhooks` 编的 `finyard-ssh-test`（密码、口令存进 `<根>/secrets.toml`，不碰钥匙串；家目录换成 `<根>/fakehome`）。
//! 使用方是 testkit 的 `sshcons`（`testkit/ssh_roles.rs`），当终端用：往连接里打字、在读到的字里找。
mod common;
use common::*;
use finyard_core::procinfo::footprint;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const SSH: &str = "finyard.ssh";
const T: &str = "test.term";
const T2: &str = "test.term2";
/// 127.0.0.1:2422，密码登录
const H: &str = "h0000a001";
const SERVER: &str = "finyard-test-sshd";
const PW: &str = "finyard-test-pw";

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn home_of(name: &str) -> PathBuf {
    std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("fyt-{name}-{}-0", std::process::id()))
}

/// 起测试用主程序。插件看的环境：测试的密码文件、假的家目录，加上 `env`。
fn new(name: &str, env: &[(&str, &str)]) -> Run {
    let home = home_of(name);
    let (sec, fake) = (home.join("secrets.toml"), home.join("fakehome"));
    let mut e: Vec<(&str, &str)> = vec![
        ("FINYARD_SSH_TEST_SECRETS", sec.to_str().unwrap()),
        ("FINYARD_SSH_TEST_HOME", fake.to_str().unwrap()),
        // SSH 插件（带界面）装在用户目录里
        ("TESTHOST_USER_SLINT", "1"),
    ];
    e.extend_from_slice(env);
    let r = Run::make("ssh", name, &e, None, false);
    assert_eq!(r.home, home, "根目录的算法和 common 的对不上");
    std::fs::create_dir_all(fake.join(".ssh")).unwrap();
    r
}

fn data(r: &Run) -> PathBuf {
    r.home.join("data").join(SSH)
}

/// 主机列表：测试机（`H`）加上 `extra`（`[[host]]` 块）。
fn hosts(r: &Run, extra: &str) {
    let d = data(r);
    std::fs::create_dir_all(&d).unwrap();
    let text = format!(
        "import_asked = true\n[[host]]\nid = \"{H}\"\nname = \"测试机\"\nhost = \"127.0.0.1\"\nport = 2422\nuser = \"tester\"\nauth = \"password\"\n{extra}"
    );
    std::fs::write(d.join("hosts.toml"), text).unwrap();
}

/// 服务器的钥匙记进插件自己的 known_hosts（2422、2423 和 `inner` 用的是同一个镜像，钥匙一样）。只连本机。
/// 钥匙从测试容器里读（不扫端口）：2422 上是别的服务器时指纹对不上、连不上，不会拿错的服务器当结果。
fn trust(r: &Run) {
    let text: String = server("cat /etc/ssh/ssh_host_*_key.pub")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| format!("[127.0.0.1]:2422 {}\n", l.split_whitespace().take(2).collect::<Vec<_>>().join(" ")))
        .collect();
    assert!(text.contains("ssh-ed25519"), "测试容器里读不到钥匙：{text}");
    let mut all = text.clone();
    for name in ["[127.0.0.1]:2423", "inner"] {
        all.push_str(&text.replace("[127.0.0.1]:2422", name));
    }
    std::fs::create_dir_all(data(r)).unwrap();
    std::fs::write(data(r).join("known_hosts"), all).unwrap();
}

/// 测试的密码文件里存一项。
fn secret(r: &Run, id: &str, kind: &str, value: &str) {
    let p = r.home.join("secrets.toml");
    let mut t = std::fs::read_to_string(&p).unwrap_or_default();
    t.push_str(&format!("\"{id}/{kind}\" = \"{value}\"\n"));
    std::fs::write(p, t).unwrap();
}

fn secrets_text(r: &Run) -> String {
    r.file("secrets.toml")
}

/// 用户插件文件夹里放 SSH 插件（检查用的那份）和使用方。
fn put_plugins(r: &Run, consumers: &[&str]) {
    let d = r.home.join("plugins").join(SSH);
    std::fs::create_dir_all(d.join("bin")).unwrap();
    let bin = bin_dir().join("finyard-ssh-test");
    assert!(
        bin.exists(),
        "没有 {}：先 cargo build -p finyard-ssh --features testhooks（scripts/ssh.sh 会做）",
        bin.display()
    );
    link(&bin, &d.join("bin/finyard-ssh"));
    std::fs::copy(repo().join("plugins/ssh/plugin.toml"), d.join("plugin.toml")).unwrap();
    for id in consumers {
        let c = r.home.join("plugins").join(id);
        std::fs::create_dir_all(&c).unwrap();
        if !c.join("testkit").exists() {
            link(&r.home.join("dist/testkit"), &c.join("testkit"));
        }
        let toml = format!(
            "id = \"{id}\"\nname = \"测试 {id}\"\nversion = \"0.1\"\nprotocol = 1\nuses = [\"ssh.shell\"]\n[process]\nexec = \"testkit\"\nargs = [\"sshcons\"]\n"
        );
        std::fs::write(c.join("plugin.toml"), toml).unwrap();
    }
}

fn plugin_state(l: &str) -> &str {
    l.split_whitespace().nth(4).unwrap_or("")
}

fn wait_state(r: &Run, id: &str, st: &str, from: usize, ms: u64) {
    let pat = format!("PLUGIN u/{id} ");
    let end = Instant::now() + Duration::from_millis(ms);
    while !r.all().iter().skip(from).any(|l| l.contains(&pat) && plugin_state(l) == st) {
        assert!(Instant::now() < end, "[{}] {ms} ms 内 {id} 没到「{st}」", r.name);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 放好插件，启用，等使用方看到 SSH 插件 `up`。
fn start(r: &mut Run, consumers: &[&str]) {
    put_plugins(r, consumers);
    let from = r.all().len();
    let ids: Vec<&str> = std::iter::once(SSH).chain(consumers.iter().copied()).collect();
    for id in &ids {
        wait_state(r, id, "discovered", 0, 5000);
        r.cmd(&format!("enable {id}"));
    }
    for id in &ids {
        wait_state(r, id, "running", from, 8000);
    }
    for c in consumers {
        wait_got(r, c, 0, 1, 5000, |v| v["t"] == "peer" && v["id"] == SSH && v["state"] == "up");
    }
}

fn cb(r: &mut Run, id: &str, name: &str, args: Value) {
    r.cmd(&format!("cb {id} {name} {args}"));
}

/// 第 `from` 行起，插件 `id` 写回的 `got`。
fn got(r: &Run, id: &str, from: usize) -> Vec<Value> {
    let pat = format!(" MSG {id} ");
    r.all()
        .iter()
        .skip(from)
        .filter(|l| l.contains(&pat))
        .filter_map(|l| {
            let v: Value = serde_json::from_str(&l[l.find('{')?..]).ok()?;
            (v["name"] == "got").then(|| v["value"].clone())
        })
        .collect()
}

fn wait_got(r: &Run, id: &str, from: usize, n: usize, ms: u64, f: impl Fn(&Value) -> bool) -> Vec<Value> {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        let v: Vec<_> = got(r, id, from).into_iter().filter(|x| f(x)).collect();
        if v.len() >= n {
            return v;
        }
        if Instant::now() >= end {
            let all: Vec<String> = got(r, id, from).iter().map(Value::to_string).collect();
            panic!(
                "[{}] {ms} ms 内 {id} 只有 {} 个要的，要 {n} 个。它收到的：\n{}",
                r.name,
                v.len(),
                all.join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 开一个会话（`T` 或 `T2`），等 `open` 的回包，返回它。
fn open_on(r: &mut Run, who: &str, tag: &str, host: &str) -> Value {
    let from = r.all().len();
    cb(r, who, "open", json!([tag, {"host": host, "cols": 80, "rows": 24}]));
    wait_got(r, who, from, 1, 5000, |v| v["t"] == "opened" && v["tag"] == tag).remove(0)
}

fn open(r: &mut Run, tag: &str, host: &str) -> Value {
    open_on(r, T, tag, host)
}

static WANT: AtomicU64 = AtomicU64::new(1);

/// 在这个会话读到的字里，从上次对上的地方往后等这段字。返回（从 `open` 起的毫秒，这一段字）。
fn want_on(r: &mut Run, who: &str, tag: &str, text: &str, ms: u64) -> (f64, String) {
    let id = WANT.fetch_add(1, Ordering::SeqCst);
    let from = r.all().len();
    cb(r, who, "want", json!([tag, text, id]));
    let v = wait_got(r, who, from, 1, ms, |v| v["t"] == "seen" && v["id"] == id).remove(0);
    let seen = v["text"].as_str().unwrap_or("").to_string();
    r.note(&format!(
        "[{tag}] 读到「{text}」：{:?}",
        seen.chars().rev().take(160).collect::<String>().chars().rev().collect::<String>()
    ));
    (v["ms"].as_f64().unwrap_or(0.0), seen)
}

fn want(r: &mut Run, tag: &str, text: &str, ms: u64) -> (f64, String) {
    want_on(r, T, tag, text, ms)
}

fn typ(r: &mut Run, tag: &str, text: &str) {
    typ_on(r, T, tag, text);
}

fn typ_on(r: &mut Run, who: &str, tag: &str, text: &str) {
    cb(r, who, "type", json!([tag, text]));
}

fn close(r: &mut Run, tag: &str) {
    cb(r, T, "close", json!([tag]));
}

/// 等这个会话读到结尾。
fn wait_eof(r: &mut Run, tag: &str, ms: u64) {
    wait_got(r, T, 0, 1, ms, |v| v["t"] == "eof" && v["tag"] == tag);
}

/// 登录到出提示符：信任（问的话）、密码（问的话）、不存。
fn login(r: &mut Run, tag: &str) -> String {
    let (_, s) = want(r, tag, "$ ", 15000);
    s
}

/// 在测试服务器里跑一句 sh。docker 跑不了、容器不在：当场失败，不把查不到当成「没有」。
fn server(cmd: &str) -> String {
    let out = Command::new("docker").args(["exec", SERVER, "sh", "-c", cmd]).output().expect("docker 起不来");
    assert!(
        out.status.success(),
        "docker exec {SERVER} 没成（{}）：{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// 服务器上 tester 登录过的连接：每条一个 `sshd-session: tester [priv]`。
fn conns() -> Vec<String> {
    server("ps -eo args | grep '^sshd-session: tester \\[priv\\]' || true")
        .lines()
        .map(str::to_string)
        .collect()
}

/// 每条连接上开着的终端：`sshd-session: tester@pts/0,pts/1` 这类，一条连接一行。
fn ttys() -> Vec<String> {
    server("ps -eo args | grep '^sshd-session: tester@' || true")
        .lines()
        .map(str::to_string)
        .collect()
}

/// tester 的 bash 有几个。
fn bashes() -> usize {
    server("pgrep -u tester -x bash | wc -l").trim().parse().unwrap_or(99)
}

/// 等到 `f` 为真，最多 `ms`；返回用了几毫秒，到点了返回 `None`。
fn until(ms: u64, f: impl Fn() -> bool) -> Option<u64> {
    let t = Instant::now();
    loop {
        if f() {
            return Some(t.elapsed().as_millis() as u64);
        }
        if t.elapsed() >= Duration::from_millis(ms) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 上一项留下的连接、shell 先等它们没了（最多 5 秒），免得算到这一项头上。
fn server_quiet(r: &mut Run) {
    let ms = until(5000, || conns().is_empty() && bashes() == 0);
    r.note(&format!("开始前服务器上 tester 的连接 {:?}，bash {} 个（等了 {ms:?} ms）", conns(), bashes()));
    assert!(ms.is_some(), "上一项留下的连接、shell 5 秒没走，这一项的数会算错");
}

fn sid(v: &Value) -> String {
    v["ok"]["session"].as_str().unwrap_or("").to_string()
}

/// 问答出在连接里；错一次再对；答 `y` 以后测试的密码文件里有；重起插件再连不问。
#[test]
#[ignore]
fn s_password() {
    let mut r = new("s-password", &[]);
    hosts(&r, "");
    start(&mut r, &[T]);
    let o = open(&mut r, "a", H);
    assert!(sid(&o).starts_with('s'), "{o}");
    want(&mut r, "a", "正在连接 测试机（tester@127.0.0.1:2422）…", 5000);
    want(&mut r, "a", "信任它并连接吗？（yes/no）", 5000);
    typ(&mut r, "a", "yes\r");
    want(&mut r, "a", "tester@127.0.0.1 的密码：", 5000);
    typ(&mut r, "a", "wrong\r");
    want(&mut r, "a", "密码不对，再试一次。", 10000);
    want(&mut r, "a", "的密码：", 5000);
    typ(&mut r, "a", &format!("{PW}\r"));
    let (_, s) = want(&mut r, "a", "存进钥匙串吗？（y/N）", 5000);
    assert!(!s.contains(PW) && !s.contains("wrong"), "密码回显了：{s}");
    typ(&mut r, "a", "y\r");
    login(&mut r, "a");
    typ(&mut r, "a", "echo fy-$((6*7))\r");
    want(&mut r, "a", "fy-42", 5000);
    let kh = r.file(&format!("data/{SSH}/known_hosts"));
    assert!(kh.contains("[127.0.0.1]:2422"), "known_hosts 没记：{kh}");
    let ms = until(3000, || secrets_text(&r).contains(&format!("\"{H}/password\" = \"{PW}\"")));
    r.note(&format!("RESULT 第一次：信任、错一次、再对、存了；known_hosts 记了；密码文件 {ms:?} ms 后有了"));
    assert!(ms.is_some(), "密码文件里没有：{}", secrets_text(&r));
    // 重起插件：内存里的没了，只能从钥匙串（测试的密码文件）拿
    let from = r.all().len();
    r.cmd(&format!("again {SSH}"));
    wait_state(&r, SSH, "running", from, 8000);
    wait_got(&r, T, from, 1, 5000, |v| v["t"] == "peer" && v["id"] == SSH && v["state"] == "up");
    open(&mut r, "b", H);
    let s = login(&mut r, "b");
    assert!(!s.contains("密码") && !s.contains("yes/no"), "又问了：{s}");
    typ(&mut r, "b", "echo fy-$((6*7))\r");
    want(&mut r, "b", "fy-42", 5000);
    r.note("RESULT 重起插件再连：没问密码、没问指纹，出提示符，命令能跑");
    r.finish();
}

/// 第一次答 `no`：没连、没记；答 `yes`：记了；known_hosts 里给这台换一把别的钥匙：拒连，写明文件和行。
#[test]
#[ignore]
fn s_hostkey() {
    let mut r = new("s-hostkey", &[("FINYARD_SSH_TEST_IDLE_MS", "300")]);
    hosts(&r, "");
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    open(&mut r, "a", H);
    let (_, s) = want(&mut r, "a", "（yes/no）", 5000);
    assert!(s.contains("SHA256:"), "没给指纹：{s}");
    typ(&mut r, "a", "no\r");
    want(&mut r, "a", "没连。", 5000);
    wait_eof(&mut r, "a", 3000);
    let kh = data(&r).join("known_hosts");
    assert!(!kh.exists() || !r.file(&format!("data/{SSH}/known_hosts")).contains("2422"), "答了 no 还记了");
    r.note("RESULT 答 no：写「没连。」，连接关了，known_hosts 没记");
    open(&mut r, "b", H);
    want(&mut r, "b", "（yes/no）", 5000);
    typ(&mut r, "b", "yes\r");
    login(&mut r, "b");
    let text = r.file(&format!("data/{SSH}/known_hosts"));
    assert!(text.contains("[127.0.0.1]:2422"), "{text}");
    r.note(&format!("RESULT 答 yes：记了 {}", text.trim()));
    close(&mut r, "b");
    // 空着 300 毫秒后断开，下次连要重新核对指纹
    let gone = until(5000, || conns().is_empty());
    assert!(gone.is_some(), "空着的连接没断：{:?}", conns());
    // 换成别的钥匙（同算法）
    let fake = "AAAAC3NzaC1lZDI1NTE5AAAAIEztW2/wq63DFiLY8YjofZvyPdt+P+ewZdKR61Mv9BwK";
    std::fs::write(&kh, format!("# 第一行是注释\n[127.0.0.1]:2422 ssh-ed25519 {fake}\n")).unwrap();
    open(&mut r, "c", H);
    let (_, s) = want(&mut r, "c", "删掉那一行再连。", 8000);
    wait_eof(&mut r, "c", 3000);
    assert!(s.contains(&format!("{} 第 2 行", kh.display())) && s.contains("先用别的办法核对新指纹"), "{s}");
    assert!(!s.contains("（yes/no）"), "换了钥匙还问：{s}");
    r.note("RESULT 换了钥匙：拒连，写明文件和第 2 行（注释也算行），没问信不信");
    r.finish();
}

/// 2423 只开键盘问答：打一次密码，第一问由插件答，出提示符。
#[test]
#[ignore]
fn s_kbdint() {
    let mut r = new("s-kbdint", &[]);
    hosts(
        &r,
        "[[host]]\nid = \"h0000a002\"\nname = \"问答机\"\nhost = \"127.0.0.1\"\nport = 2423\nuser = \"tester\"\nauth = \"password\"\n",
    );
    trust(&r);
    start(&mut r, &[T]);
    open(&mut r, "a", "h0000a002");
    want(&mut r, "a", "tester@127.0.0.1 的密码：", 5000);
    typ(&mut r, "a", &format!("{PW}\r"));
    want(&mut r, "a", "存进钥匙串吗？（y/N）", 8000);
    typ(&mut r, "a", "\r");
    let s = login(&mut r, "a");
    assert!(!s.contains("Password"), "服务器的问没由插件答：{s}");
    r.note("RESULT 只开键盘问答的端口：打一次密码，服务器的 Password: 由插件答，出提示符");
    r.finish();
}

/// 经跳板连里面那台：跳板的问前面带「（跳板 测试机）」，里面那台问自己的密码，`hostname` 是 inner。
#[test]
#[ignore]
fn s_jump() {
    let mut r = new("s-jump", &[]);
    hosts(
        &r,
        &format!("[[host]]\nid = \"h0000a003\"\nname = \"里面\"\nhost = \"inner\"\nport = 22\nuser = \"tester\"\nauth = \"password\"\njump = \"{H}\"\n"),
    );
    trust(&r);
    start(&mut r, &[T]);
    open(&mut r, "a", "h0000a003");
    want(&mut r, "a", "（跳板 测试机）正在连接 测试机（tester@127.0.0.1:2422）…", 5000);
    want(&mut r, "a", "（跳板 测试机）tester@127.0.0.1 的密码：", 5000);
    typ(&mut r, "a", &format!("{PW}\r"));
    want(&mut r, "a", "（跳板 测试机）存进钥匙串吗？", 8000);
    typ(&mut r, "a", "\r");
    want(&mut r, "a", "正在连接 里面（tester@inner:22）…", 8000);
    want(&mut r, "a", "tester@inner 的密码：", 8000);
    typ(&mut r, "a", &format!("{PW}\r"));
    want(&mut r, "a", "存进钥匙串吗？", 8000);
    typ(&mut r, "a", "\r");
    login(&mut r, "a");
    typ(&mut r, "a", "echo host-$(hostname)\r");
    want(&mut r, "a", "host-inner", 5000);
    r.note("RESULT 经跳板：两跳各问各的，hostname 是 inner");
    r.finish();
}

/// 同一台再开一块：不问，300 毫秒内出提示符；服务器上是同一条连接上的两个通道。
#[test]
#[ignore]
fn s_share() {
    let mut r = new("s-share", &[]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    server_quiet(&mut r);
    open(&mut r, "a", H);
    login(&mut r, "a");
    open(&mut r, "b", H);
    let (ms, s) = want(&mut r, "b", "$ ", 5000);
    assert!(!s.contains("正在连接"), "第二块又连了一次：{s}");
    let (c, t) = (conns(), ttys());
    r.note(&format!("RESULT 第二块 {ms:.0} ms 出提示符；服务器上 tester 的连接 {c:?}，终端 {t:?}"));
    assert!(ms <= 300.0, "第二块 {ms} ms 才出提示符");
    assert!(c.len() == 1 && t.len() == 1 && t[0].contains(','), "不是一条连接上的两个通道：{c:?} {t:?}");
    r.finish();
}

/// 两块同时开：第二块写「等另一块终端登录」；第一块取消以后第二块接着问。
#[test]
#[ignore]
fn s_wait_login() {
    let mut r = new("s-wait-login", &[]);
    hosts(
        &r,
        "[[host]]\nid = \"h0000a002\"\nname = \"测试机二\"\nhost = \"127.0.0.1\"\nport = 2422\nuser = \"tester\"\nauth = \"password\"\n",
    );
    trust(&r);
    start(&mut r, &[T]);
    open(&mut r, "a", H);
    want(&mut r, "a", "的密码：", 5000);
    open(&mut r, "b", H);
    want(&mut r, "b", "等另一块终端登录 测试机…", 5000);
    typ(&mut r, "a", "\x03");
    want(&mut r, "a", "已取消。", 5000);
    wait_eof(&mut r, "a", 3000);
    want(&mut r, "b", "的密码：", 8000);
    typ(&mut r, "b", &format!("{PW}\r"));
    want(&mut r, "b", "存进钥匙串吗？", 8000);
    typ(&mut r, "b", "\r");
    login(&mut r, "b");
    // 问的那一块直接关掉（不按 Ctrl+C）：等着的那块 2 秒内接着问
    open(&mut r, "c", "h0000a002");
    want(&mut r, "c", "的密码：", 5000);
    open(&mut r, "d", "h0000a002");
    want(&mut r, "d", "等另一块终端登录 测试机二…", 5000);
    close(&mut r, "c");
    let (ms, _) = want(&mut r, "d", "的密码：", 2000);
    r.note(&format!(
        "RESULT 第二块先等着；第一块 Ctrl+C 取消、连接关了；第二块接着问，登录成了。问的那块直接关掉：等着的那块（开了 {ms:.0} ms 后）接着问"
    ));
    r.finish();
}

/// 问的时候 Ctrl+C：写「已取消。」，连接关了；服务器上那条没登录完的连接没了，没有 shell。
#[test]
#[ignore]
fn s_cancel() {
    let mut r = new("s-cancel", &[]);
    hosts(&r, "");
    trust(&r);
    start(&mut r, &[T]);
    server_quiet(&mut r);
    open(&mut r, "a", H);
    want(&mut r, "a", "的密码：", 5000);
    let pre = server("ps -eo args | grep -c '^sshd-session' || true");
    typ(&mut r, "a", "\x03");
    want(&mut r, "a", "已取消。", 5000);
    wait_eof(&mut r, "a", 3000);
    let ms = until(3000, || server("ps -eo args | grep -c '^sshd-session' || true").trim() == "0");
    r.note(&format!(
        "RESULT 取消前服务器上的 sshd-session {} 个；取消后 {ms:?} ms 没了；tester 的 bash {} 个",
        pre.trim(),
        bashes()
    ));
    assert!(pre.trim() != "0", "取消前没见到服务器上的连接");
    assert!(ms.is_some(), "取消后服务器上还留着连接");
    assert_eq!(bashes(), 0);
    r.finish();
}

/// 登录前改大小：远端 `stty size` 是最后那次的；别的插件、旧一代的 `resize` 回 `not_found`。
#[test]
#[ignore]
fn s_resize() {
    let mut r = new("s-resize", &[]);
    hosts(&r, "");
    trust(&r);
    start(&mut r, &[T, T2]);
    let o = open(&mut r, "a", H);
    let s = sid(&o);
    want(&mut r, "a", "的密码：", 5000);
    for (c, rows) in [(100, 30), (120, 40)] {
        let from = r.all().len();
        cb(&mut r, T, "resize", json!([s, c, rows]));
        let v = wait_got(&r, T, from, 1, 3000, |v| v["t"] == "resize").remove(0);
        assert!(v["ok"].is_object(), "{v}");
    }
    let from = r.all().len();
    cb(&mut r, T, "resize", json!([s, 0, 10]));
    let bad = wait_got(&r, T, from, 1, 3000, |v| v["t"] == "resize").remove(0);
    typ(&mut r, "a", &format!("{PW}\r"));
    want(&mut r, "a", "存进钥匙串吗？", 8000);
    typ(&mut r, "a", "\r");
    login(&mut r, "a");
    typ(&mut r, "a", "stty size\r");
    want(&mut r, "a", "40 120", 5000);
    let from = r.all().len();
    cb(&mut r, T2, "resize", json!([s, 90, 20]));
    let other = wait_got(&r, T2, from, 1, 3000, |v| v["t"] == "resize").remove(0);
    // 旧一代：使用方重起，拿旧的会话号来改
    let from = r.all().len();
    r.cmd(&format!("again {T}"));
    wait_state(&r, T, "running", from, 8000);
    wait_got(&r, T, from, 1, 5000, |v| v["t"] == "peer" && v["state"] == "up");
    let from = r.all().len();
    cb(&mut r, T, "resize", json!([s, 90, 20]));
    let old = wait_got(&r, T, from, 1, 3000, |v| v["t"] == "resize").remove(0);
    r.note(&format!("RESULT 登录前改两次，stty size 是 40 120；0 列 {bad}；别的插件 {other}；旧一代 {old}"));
    assert_eq!(bad["code"], "bad_args");
    assert_eq!(other["code"], "not_found");
    assert_eq!(old["code"], "not_found");
    r.finish();
}

/// 重起测试服务器：每个会话写「连接断了，N 秒后重连」；回来以后写「重新连上了」，新 shell 能用，不再问密码（这次打的、没存）。
#[test]
#[ignore]
fn s_reconnect() {
    let mut r = new("s-reconnect", &[]);
    hosts(&r, "");
    trust(&r);
    start(&mut r, &[T]);
    open(&mut r, "a", H);
    want(&mut r, "a", "的密码：", 5000);
    typ(&mut r, "a", &format!("{PW}\r"));
    want(&mut r, "a", "存进钥匙串吗？", 8000);
    typ(&mut r, "a", "\r");
    login(&mut r, "a");
    open(&mut r, "b", H);
    login(&mut r, "b");
    let t = Instant::now();
    let st = Command::new(repo().join("scripts/test-sshd.sh")).arg("restart").status().unwrap();
    assert!(st.success(), "重起测试服务器失败");
    r.note(&format!("重起测试服务器用了 {} ms", t.elapsed().as_millis()));
    for tag in ["a", "b"] {
        want(&mut r, tag, "秒后重连]", 10000);
    }
    let mut asked = false;
    for tag in ["a", "b"] {
        let (_, s) = want(&mut r, tag, "[重新连上了]", 40000);
        asked |= s.contains("密码");
        let (_, s) = want(&mut r, tag, "$ ", 10000);
        asked |= s.contains("密码");
        typ(&mut r, tag, "echo fy-$((6*7))\r");
        want(&mut r, tag, "fy-42", 5000);
    }
    r.note(&format!(
        "RESULT 重起服务器 {} ms 后两块都重新连上，命令能跑；问过密码：{asked}",
        t.elapsed().as_millis()
    ));
    assert!(!asked, "重连时又问了密码");
    assert!(secrets_text(&r).is_empty(), "答了不存却存了");
    r.finish();
}

/// 最后一个关了以后连接还在（钩子把 60 秒改成 1 秒），到点断开（服务器上这个连接没了）。
#[test]
#[ignore]
fn s_idle() {
    let mut r = new("s-idle", &[("FINYARD_SSH_TEST_IDLE_MS", "1000")]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    server_quiet(&mut r);
    open(&mut r, "a", H);
    login(&mut r, "a");
    close(&mut r, "a");
    std::thread::sleep(Duration::from_millis(400));
    let mid = conns();
    let gone = until(3000, || conns().is_empty());
    r.note(&format!("RESULT 关了 400 ms 时服务器上的连接 {mid:?}；之后 {gone:?} ms 没了"));
    assert_eq!(mid.len(), 1, "空着的时候连接不在了");
    assert!(gone.is_some(), "到点没断开");
    r.finish();
}

/// 使用方关掉连接：1 秒内服务器上那个 shell 没了（先见到它在跑）。
#[test]
#[ignore]
fn s_close_remote() {
    let mut r = new("s-close-remote", &[]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    open(&mut r, "a", H);
    login(&mut r, "a");
    typ(&mut r, "a", "sleep 7781\r");
    let seen = until(3000, || server("pgrep -f '[s]leep 7781' || true").trim() != "");
    assert!(seen.is_some(), "没见到远端在跑");
    close(&mut r, "a");
    let gone = until(3000, || server("pgrep -f '[s]leep 7781' || true").trim() == "" && bashes() == 0);
    r.note(&format!("RESULT 远端的 sleep 先在跑；关连接后 {gone:?} ms 那个 shell 和 sleep 都没了"));
    assert!(gone.is_some_and(|ms| ms <= 1000), "关连接后远端的 shell 1 秒内没关：{gone:?}");
    r.finish();
}

/// 钩子让开 shell 慢 1 秒，这期间改大小（开 shell 用的还是旧的）：接上 shell 时补发，远端 `stty size` 是新的。
#[test]
#[ignore]
fn s_resize_attach() {
    let mut r = new("s-resize-attach", &[("FINYARD_SSH_TEST_SLOW_SHELL", "1")]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    let s = sid(&open(&mut r, "a", H));
    want(&mut r, "a", "[测试：开 shell 慢 1 秒]", 8000);
    let from = r.all().len();
    cb(&mut r, T, "resize", json!([s, 101, 31]));
    let v = wait_got(&r, T, from, 1, 3000, |v| v["t"] == "resize").remove(0);
    assert!(v["ok"].is_object(), "{v}");
    login(&mut r, "a");
    typ(&mut r, "a", "stty size\r");
    want(&mut r, "a", "31 101", 5000);
    r.note("RESULT 开 shell 途中改成 101×31：接上以后远端 stty size 是 31 101");
    r.finish();
}

/// 钩子让开 shell 慢 1 秒，这期间使用方关掉连接：shell 开好后马上被关，服务器上没留下。
#[test]
#[ignore]
fn s_late_shell() {
    let mut r = new("s-late-shell", &[("FINYARD_SSH_TEST_SLOW_SHELL", "1")]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    server_quiet(&mut r);
    open(&mut r, "a", H);
    want(&mut r, "a", "[测试：开 shell 慢 1 秒]", 8000);
    close(&mut r, "a");
    let logged = until(5000, || r.file(&format!("logs/plugins/{SSH}.log")).contains("晚到的 shell 开好马上关了"));
    std::thread::sleep(Duration::from_millis(500));
    let n = bashes();
    r.note(&format!(
        "RESULT 晚到的 shell：日志 {logged:?} ms 后记了马上关；tester 的 bash {n} 个；连接 {:?}",
        conns()
    ));
    assert!(logged.is_some(), "日志里没有晚到的 shell");
    assert_eq!(n, 0, "服务器上留了 shell");
    r.finish();
}

/// 有口令的私钥：问口令，答 `y` 存；装钥匙用 docker exec 写进容器，测完删掉。
#[test]
#[ignore]
fn s_key() {
    let mut r = new("s-key", &[]);
    let key = r.home.join("fakehome/.ssh/id_fy");
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "pp-fy", "-C", "fy-s-key", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(st.success());
    let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    server(&format!(
        "mkdir -p /home/tester/.ssh && echo '{}' >> /home/tester/.ssh/authorized_keys && chown -R tester:tester /home/tester/.ssh && chmod 700 /home/tester/.ssh && chmod 600 /home/tester/.ssh/authorized_keys",
        pubkey.trim()
    ));
    hosts(
        &r,
        &format!(
            "[[host]]\nid = \"h0000a004\"\nname = \"钥匙机\"\nhost = \"127.0.0.1\"\nport = 2422\nuser = \"tester\"\nauth = \"key\"\nkey = \"{}\"\n",
            key.display()
        ),
    );
    trust(&r);
    start(&mut r, &[T]);
    open(&mut r, "a", "h0000a004");
    want(&mut r, "a", &format!("私钥 {} 的口令：", key.display()), 5000);
    typ(&mut r, "a", "wrong\r");
    want(&mut r, "a", "口令不对，再试一次。", 5000);
    want(&mut r, "a", "的口令：", 5000);
    typ(&mut r, "a", "pp-fy\r");
    want(&mut r, "a", "存进钥匙串吗？", 5000);
    typ(&mut r, "a", "y\r");
    login(&mut r, "a");
    let ok = until(3000, || secrets_text(&r).contains("\"h0000a004/passphrase\" = \"pp-fy\""));
    server("sed -i '/fy-s-key/d' /home/tester/.ssh/authorized_keys");
    r.note(&format!("RESULT 有口令的私钥：错一次再对，登录成了；口令 {ok:?} ms 后存进测试的密码文件"));
    assert!(ok.is_some());
    r.finish();
}

/// ssh-agent：测试里起一个、加一把钥匙，插件用它登录，不问。
#[test]
#[ignore]
fn s_agent() {
    let home = home_of("s-agent");
    let sock = std::env::temp_dir().join(format!("fy-agent-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    /// 测试失败时也杀掉 agent
    struct Agent(std::process::Child, PathBuf);
    impl Drop for Agent {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let agent = Agent(
        Command::new("ssh-agent")
            .arg("-D")
            .arg("-a")
            .arg(&sock)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
        sock.clone(),
    );
    until(3000, || sock.exists());
    let mut r = new("s-agent", &[("SSH_AUTH_SOCK", sock.to_str().unwrap())]);
    assert_eq!(r.home, home);
    let key = r.home.join("id_agent");
    assert!(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "fy-s-agent", "-f"])
            .arg(&key)
            .status()
            .unwrap()
            .success()
    );
    assert!(Command::new("ssh-add").arg(&key).env("SSH_AUTH_SOCK", &sock).status().unwrap().success());
    let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    server(&format!(
        "mkdir -p /home/tester/.ssh && echo '{}' >> /home/tester/.ssh/authorized_keys && chown -R tester:tester /home/tester/.ssh && chmod 700 /home/tester/.ssh && chmod 600 /home/tester/.ssh/authorized_keys",
        pubkey.trim()
    ));
    hosts(
        &r,
        "[[host]]\nid = \"h0000a005\"\nname = \"代理机\"\nhost = \"127.0.0.1\"\nport = 2422\nuser = \"tester\"\nauth = \"agent\"\n",
    );
    trust(&r);
    start(&mut r, &[T]);
    open(&mut r, "a", "h0000a005");
    let s = login(&mut r, "a");
    server("sed -i '/fy-s-agent/d' /home/tester/.ssh/authorized_keys");
    drop(agent);
    r.note("RESULT ssh-agent 里的钥匙：没问，出提示符");
    assert!(!s.contains("密码") && !s.contains("口令"), "{s}");
    r.finish();
}

/// 写到一半被杀（钩子）文件不坏；坏档改名留着，从空的开始。
#[test]
#[ignore]
fn s_hosts_file() {
    let mut r = new("s-hosts-file", &[("FINYARD_SSH_TEST_SAVE_DIE", "1")]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    let before = r.file(&format!("data/{SSH}/hosts.toml"));
    start(&mut r, &[T]);
    // 登录成了要记「上次连的时刻」，写盘：钩子在写完临时文件、改名之前让插件退出
    open(&mut r, "a", H);
    let tmp = until(10000, || {
        std::fs::read_dir(data(&r))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("hosts.tmp-"))
    });
    assert!(tmp.is_some(), "没走到写临时文件那一步");
    std::thread::sleep(Duration::from_millis(300));
    let after = r.file(&format!("data/{SSH}/hosts.toml"));
    assert_eq!(before, after, "写到一半被杀，原文件变了");
    r.note("RESULT 写临时文件后被杀：hosts.toml 一字没变，临时文件留着");
    // 坏档：改名留着，从空的开始
    std::fs::write(data(&r).join("hosts.toml"), "这不是 toml [[[").unwrap();
    let from = r.all().len();
    r.cmd(&format!("again {SSH}"));
    wait_state(&r, SSH, "running", from, 8000);
    wait_got(&r, T, from, 1, 5000, |v| v["t"] == "peer" && v["id"] == SSH && v["state"] == "up");
    let from = r.all().len();
    cb(&mut r, T, "hosts", json!([]));
    let v = wait_got(&r, T, from, 1, 3000, |v| v["t"] == "hosts").remove(0);
    let bad: Vec<_> = std::fs::read_dir(data(&r))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("hosts.toml.bad-"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    r.note(&format!("RESULT 坏档：hosts 回 {v}；改名留着的 {bad:?}"));
    assert_eq!(v["ok"]["hosts"], json!([]));
    assert_eq!(bad, ["这不是 toml [[["]);
    assert!(r.file(&format!("logs/plugins/{SSH}.log")).contains("主机列表坏了"));
    r.finish();
}

/// 从 `~/.ssh/config` 导入主机：验证新增、跳过、跳板关联及幂等重导，且不触碰凭据文件。
#[test]
#[ignore]
fn s_import() {
    let mut r = new("s-import", &[]);
    let fake = r.home.join("fakehome");
    std::fs::write(
        fake.join(".ssh/config"),
        "Host app\n  HostName 10.0.0.5\n  User ops\n  ProxyJump bastion\nHost bastion\n  HostName 10.0.0.9\n  User ops\nHost multi\n  HostName 10.0.0.6\n  ProxyJump a,b\nHost *.x\n  User q\n",
    )
    .unwrap();
    std::fs::create_dir_all(data(&r)).unwrap();
    std::fs::write(data(&r).join("hosts.toml"), "import_asked = true\n").unwrap();
    secret(&r, "hffffffff", "password", "untouched");
    let sec0 = secrets_text(&r);
    start(&mut r, &[T]);
    cb(&mut r, SSH, "import", json!([]));
    let ok = until(5000, || r.file(&format!("data/{SSH}/hosts.toml")).contains("bastion"));
    assert!(ok.is_some(), "导入后没写盘");
    let from = r.all().len();
    cb(&mut r, T, "hosts", json!([]));
    let v = wait_got(&r, T, from, 1, 3000, |v| v["t"] == "hosts").remove(0);
    let names: Vec<String> = v["ok"]["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap().to_string())
        .collect();
    let saved = r.file(&format!("data/{SSH}/hosts.toml"));
    // 再导一次：全跳过
    cb(&mut r, SSH, "import", json!([]));
    std::thread::sleep(Duration::from_millis(500));
    let again = r.file(&format!("data/{SSH}/hosts.toml"));
    let note: Vec<String> = r.all().iter().filter(|l| l.contains("导入了")).cloned().collect();
    r.note(&format!("RESULT 导入的主机 {names:?}；通知 {note:?}"));
    r.note(&format!("RESULT 存的：{saved}"));
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(sorted, ["app", "bastion"]);
    let block = |n: &str| {
        saved
            .split("[[host]]")
            .find(|b| b.contains(&format!("name = \"{n}\"")))
            .unwrap_or("")
            .to_string()
    };
    let id_of = |n: &str| {
        block(n)
            .lines()
            .find_map(|l| l.strip_prefix("id = ").map(|s| s.trim_matches('"').to_string()))
            .unwrap()
    };
    assert!(block("app").contains(&format!("jump = \"{}\"", id_of("bastion"))));
    assert_eq!(saved, again, "再导一次变了");
    assert_eq!(secrets_text(&r), sec0, "密码文件被碰了");
    r.finish();
}

/// 3 条连接空闲时（服务器上先见到它们都在），插件内存（phys_footprint）不超过 20 MB。
#[test]
#[ignore]
fn s_mem() {
    let mut r = new("s-mem", &[]);
    let mut extra = String::new();
    for i in 1..=2 {
        extra.push_str(&format!(
            "[[host]]\nid = \"h0000b00{i}\"\nname = \"测试机{i}\"\nhost = \"127.0.0.1\"\nport = 2422\nuser = \"tester\"\nauth = \"password\"\n"
        ));
    }
    hosts(&r, &extra);
    trust(&r);
    for id in [H, "h0000b001", "h0000b002"] {
        secret(&r, id, "password", PW);
    }
    start(&mut r, &[T]);
    server_quiet(&mut r);
    for (i, id) in [H, "h0000b001", "h0000b002"].iter().enumerate() {
        let tag = format!("m{i}");
        open(&mut r, &tag, id);
        login(&mut r, &tag);
        close(&mut r, &tag);
    }
    std::thread::sleep(Duration::from_millis(500));
    let c = conns();
    // 看门进程的命令行里也有插件的路径：要的是插件自己（不是 finyard-watcher）
    let ps: Vec<_> = ps_tagged(&r.tag()).unwrap().into_iter().filter(|p| p.cmd.contains("bin/finyard-ssh")).collect();
    for p in &ps {
        r.note(&format!("进程 {} {}：{:.1} MB", p.pid, p.cmd, footprint(p.pid).unwrap_or(0) as f64 / 1048576.0));
    }
    let pid = ps.iter().find(|p| !p.cmd.contains("finyard-watcher")).map(|p| p.pid).expect("找不到插件进程");
    let mb = footprint(pid).unwrap_or(u64::MAX) as f64 / 1048576.0;
    r.note(&format!("RESULT 空着的连接 {c:?}；插件 {pid} 内存 {mb:.1} MB"));
    assert_eq!(c.len(), 3, "不是 3 条连接都在");
    assert!(mb <= 20.0, "{mb:.1} MB");
    r.finish();
}

/// 改了连法（端口）：钥匙串里那项删了；正连着的会话不动；再开走新的连接（要密码）；旧会话关了以后旧的连接马上断开。
#[test]
#[ignore]
fn s_edit() {
    let mut r = new("s-edit", &[]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    server_quiet(&mut r);
    open(&mut r, "a", H);
    login(&mut r, "a");
    // 照界面的做法：选中、改、存（名字、地址、端口、用户、私钥）
    cb(&mut r, SSH, "select", json!([H]));
    cb(&mut r, SSH, "edit", json!([]));
    cb(&mut r, SSH, "save", json!(["测试机", "127.0.0.1", "2423", "tester", ""]));
    let saved = until(3000, || r.file(&format!("data/{SSH}/hosts.toml")).contains("port = 2423"));
    assert!(saved.is_some(), "没存上");
    let deleted = until(3000, || !secrets_text(&r).contains(&format!("{H}/password")));
    typ(&mut r, "a", "echo old-$((1+1))\r");
    want(&mut r, "a", "old-2", 5000);
    open(&mut r, "b", H);
    want(&mut r, "b", "tester@127.0.0.1 的密码：", 8000);
    typ(&mut r, "b", &format!("{PW}\r"));
    want(&mut r, "b", "存进钥匙串吗？", 8000);
    typ(&mut r, "b", "\r");
    login(&mut r, "b");
    let both = conns();
    close(&mut r, "a");
    let back = until(3000, || conns().len() == 1);
    r.note(&format!(
        "RESULT 改端口：钥匙串那项 {deleted:?} ms 后删了；旧会话照常；新会话问了密码；两条连接 {both:?}；旧会话关了 {back:?} ms 后只剩一条"
    ));
    assert!(deleted.is_some(), "改了连法，钥匙串里的没删：{}", secrets_text(&r));
    assert_eq!(both.len(), 2, "新会话没开新的连接");
    assert!(back.is_some(), "旧的连接没断：{:?}", conns());
    r.finish();
}

/// 空着的连接最多 8 条：9 台都连过、都空着，最早空下来的那条断了。
#[test]
#[ignore]
fn s_idle_cap() {
    let mut r = new("s-idle-cap", &[]);
    let ids: Vec<String> = (1..=9).map(|i| format!("h0000c00{i}")).collect();
    let mut extra = String::new();
    for (i, id) in ids.iter().enumerate() {
        extra.push_str(&format!(
            "[[host]]\nid = \"{id}\"\nname = \"空闲{i}\"\nhost = \"127.0.0.1\"\nport = 2422\nuser = \"tester\"\nauth = \"password\"\n"
        ));
    }
    hosts(&r, &extra);
    trust(&r);
    for id in &ids {
        secret(&r, id, "password", PW);
    }
    start(&mut r, &[T]);
    server_quiet(&mut r);
    for (i, id) in ids.iter().enumerate() {
        let tag = format!("i{i}");
        open(&mut r, &tag, id);
        login(&mut r, &tag);
        close(&mut r, &tag);
        if i == 7 {
            let eight = until(2000, || conns().len() == 8);
            assert!(eight.is_some(), "8 条空着的没都留着：{:?}", conns());
        }
    }
    let cap = until(3000, || conns().len() == 8);
    std::thread::sleep(Duration::from_millis(500));
    let n = conns().len();
    r.note(&format!("RESULT 8 条空着时都留着；第 9 条空下来以后 {cap:?} ms 剩 8 条，半秒后还是 {n} 条"));
    assert!(cap.is_some() && n == 8, "{:?}", conns());
    r.finish();
}

/// 远端打 `exit`：只关这个会话（使用方读到结尾），不当成断线重连；同一台的另一个会话照常。
#[test]
#[ignore]
fn s_exit() {
    let mut r = new("s-exit", &[]);
    hosts(&r, "");
    trust(&r);
    secret(&r, H, "password", PW);
    start(&mut r, &[T]);
    open(&mut r, "a", H);
    login(&mut r, "a");
    open(&mut r, "b", H);
    login(&mut r, "b");
    typ(&mut r, "a", "exit\r");
    wait_eof(&mut r, "a", 5000);
    typ(&mut r, "b", "echo fy-$((6*7))\r");
    let (_, s) = want(&mut r, "b", "fy-42", 5000);
    let all: Vec<String> = got(&r, T, 0)
        .iter()
        .filter(|v| v["t"] == "seen")
        .filter_map(|v| v["text"].as_str().map(str::to_string))
        .collect();
    let relinked = all.iter().any(|t| t.contains("重连"));
    r.note(&format!(
        "RESULT 远端 exit：那个会话读到结尾；另一个照常（{}）；有没有写「重连」：{relinked}",
        s.trim()
    ));
    assert!(!relinked, "exit 被当成了断线");
    r.finish();
}
