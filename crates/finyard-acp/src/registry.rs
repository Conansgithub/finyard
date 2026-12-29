//! 官方 ACP 注册表，和人自己写的 `agents.json`：除了内置的，还能起哪些代理、怎么起。写法和用法见 `plugins/acp/REGISTRY.md`。
//!
//! - 注册表是一份 JSON，存在数据目录的 `registry-cache.json`。只有 [`refresh`] 联网，只有 [`install_binary`] 下载程序；
//!   列出代理、挑怎么起，都只看本机有什么。
//! - 从注册表读进来的东西在 [`RegistryDocument::parse`] 里就查过：号、路径、网址、环境变量不合规矩的进不来，后面不用再查。
//! - 列出来的代理，别的代理也能把事交给它。所以注册表里的默认只列 [`install_binary`] 装好的；要用 `PATH` 里同名的程序、
//!   要经 `npx`、`uvx` 现下现跑的，得人在 `agents.json` 里点名。
use crate::backend::Backend;
use crate::driver::{Driver, Log, Open};
use crate::items::cut_chars;
use crate::{acp, proc};
use finyard_core::reap::{self, Look};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const REGISTRY_URL: &str = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";
/// 注册表的缓存，在数据目录里
pub const CACHE: &str = "registry-cache.json";
/// 人自己写的那份，在数据目录里。环境变量 `FINYARD_ACP_AGENTS_FILE` 可以指到别处
pub const AGENTS: &str = "agents.json";
/// 缓存多久算旧
pub const TTL_SECS: u64 = 24 * 3600;
/// 一共最多列这么多个：核心的 `watch` 只收 32 个名字，多一个就整个不收，协调通道就接不上了
pub const MAX_BACKENDS: usize = 32;

/// 注册表最多下多久、多大
pub const REGISTRY_LIMITS: Limits = Limits { secs: 15, bytes: 2 << 20 };
/// 一个程序包最多下多久、多大
pub const BINARY_LIMITS: Limits = Limits { secs: 1800, bytes: 1 << 30 };
/// 一个包解开以后最多这么大、这么多个文件
const UNPACKED_MAX: u64 = 4 << 30;
const FILES_MAX: usize = 100_000;

/// 带参数的那一项在环境变量里的名字，见 [`Dist::find`]。里面有 0 字节，真当成环境变量用时起不来，不会漏给代理
const ARGV: &str = "\0argv";

// ───────────── 检查

/// 代理的号：`[a-z0-9][a-z0-9._-]{0,63}`。它会当文件夹名用。
pub fn id_ok(s: &str) -> bool {
    finyard_plugin::proto::short_ok(s) && s.as_bytes()[0].is_ascii_alphanumeric()
}

/// 版本号也当文件夹名用。
fn version_ok(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.as_bytes()[0].is_ascii_alphanumeric() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

/// 命令、参数里不许有 0 字节和别的控制字符。
fn plain(what: &str, s: &str) -> Result<(), String> {
    if s.chars().any(char::is_control) {
        return Err(format!("{what} 里有控制字符"));
    }
    Ok(())
}

/// 不许设的环境变量：往进程里塞动态库的、起代理时本来就要去掉的（[`proc::dropped_env`]）、`PATH`（代理用的总是登录 shell 的那份）。
fn env_ok(k: &str) -> Result<(), String> {
    if k.is_empty() || k.contains('=') || k.chars().any(char::is_control) {
        return Err(format!("环境变量名 {k:?} 不合规矩"));
    }
    if k == "PATH" || k.starts_with("LD_") || k.starts_with("DYLD_") || proc::dropped_env(k) {
        return Err(format!("环境变量 {k} 不许设"));
    }
    Ok(())
}

/// 只认 `https://`。
fn https_ok(url: &str) -> Result<(), String> {
    let host = url.strip_prefix("https://").and_then(|r| r.split(['/', '?', '#']).next());
    if host.is_none_or(str::is_empty) || url.len() > 2048 || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("网址 {:?} 不是规矩的 https 地址", cut_chars(url, 100)));
    }
    Ok(())
}

/// 包里、注册表里写的相对路径：去掉 `./`，不许是绝对的，不许有 `..`。
fn inside(name: &str) -> Result<PathBuf, String> {
    let bad = || format!("路径 {:?} 会跑到目录外面", cut_chars(name, 200));
    if name.contains('\\') || name.chars().any(char::is_control) {
        return Err(bad());
    }
    let mut out = PathBuf::new();
    for c in Path::new(name).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

/// npm 的包名 `[@scope/]name[@版本]`；PyPI 的 `name[extras]==版本`、`name@版本`。
/// 网址、git 地址、本机路径、`-` 开头的（会被当成选项）都不认。
fn package_ok(s: &str, npm: bool) -> Result<(), String> {
    let name = if npm { s.strip_prefix('@').unwrap_or(s) } else { s };
    let slashes = if npm && s.starts_with('@') { 1 } else { 0 };
    let ok = name.len() <= 256
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.matches('/').count() == slashes
        && !name.contains("/.")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+~@/=<>!,[]^".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!("包名 {:?} 不合规矩", cut_chars(s, 100)))
    }
}

/// 环境变量。值可能是密钥：打印出来只有名字。
#[derive(Clone, Default, PartialEq)]
pub struct Env(pub Vec<(String, String)>);

impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.0.iter().map(|(k, _)| k)).finish()
    }
}

impl Env {
    /// 盖上另一份，同名的用后来的。
    pub fn put(&mut self, over: &Env) {
        self.0.retain(|(k, _)| !over.0.iter().any(|(o, _)| o == k));
        self.0.extend(over.0.iter().cloned());
    }
}

/// 按类型取 JSON 里的字段。没有、`null` 是 `None`；类型不对说清是哪个，不把值写出来。
struct Obj<'a>(&'a Map<String, Value>);

impl<'a> Obj<'a> {
    fn new(v: &'a Value, what: &str) -> Result<Obj<'a>, String> {
        v.as_object().map(Obj).ok_or_else(|| format!("{what} 不是一个对象"))
    }

    fn get(&self, k: &str) -> Option<&'a Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }

    fn str(&self, k: &str) -> Result<Option<String>, String> {
        let one = |v: &Value| v.as_str().map(String::from).ok_or_else(|| format!("{k} 不是字符串"));
        self.get(k).map(one).transpose()
    }

    fn need(&self, k: &str) -> Result<String, String> {
        self.str(k)?.filter(|s| !s.is_empty()).ok_or_else(|| format!("缺 {k}"))
    }

    fn flag(&self, k: &str, default: bool) -> Result<bool, String> {
        self.get(k)
            .map_or(Ok(default), |v| v.as_bool().ok_or_else(|| format!("{k} 不是 true 或 false")))
    }

    fn list(&self, k: &str) -> Result<Option<Vec<String>>, String> {
        let Some(v) = self.get(k) else { return Ok(None) };
        let all: Option<Vec<String>> = v.as_array().and_then(|a| a.iter().map(|x| x.as_str().map(String::from)).collect());
        all.map(Some).ok_or_else(|| format!("{k} 不是字符串的数组"))
    }

    /// 命令行参数。
    fn args(&self, k: &str) -> Result<Option<Vec<String>>, String> {
        let all = self.list(k)?;
        all.iter().flatten().try_for_each(|a| plain(k, a))?;
        Ok(all)
    }

    fn env(&self) -> Result<Env, String> {
        let Some(v) = self.get("env") else { return Ok(Env::default()) };
        let mut out = vec![];
        for (k, v) in v.as_object().ok_or("env 不是一个对象")? {
            env_ok(k)?;
            let v = v.as_str().ok_or_else(|| format!("环境变量 {k} 的值不是字符串"))?;
            if v.contains('\0') {
                return Err(format!("环境变量 {k} 的值里有 0 字节"));
            }
            out.push((k.clone(), v.to_string()));
        }
        Ok(Env(out))
    }
}

// ───────────── 官方注册表

/// 官方注册表 v1。不认识的字段不管：以后加了新的照样读得了。
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryDocument {
    pub version: String,
    pub agents: Vec<RegistryAgent>,
    /// 现在是空的，里面是什么官方还没定，原样留着
    pub extensions: Vec<Value>,
    /// 没收进来的：哪一个，为什么
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegistryAgent {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub repository: Option<String>,
    pub website: Option<String>,
    pub authors: Vec<String>,
    pub license: Option<String>,
    pub license_url: Option<String>,
    pub icon: Option<String>,
    pub distribution: Distribution,
}

/// 怎么拿到它、怎么起它。几种可以都有。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Distribution {
    /// 平台键（`darwin-aarch64`）→ 程序包
    pub binary: BTreeMap<String, BinaryTarget>,
    pub npx: Option<PackageDist>,
    pub uvx: Option<PackageDist>,
    /// 没过检查、不用的：平台键或者 `npx`、`uvx` → 为什么
    pub refused: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BinaryTarget {
    pub archive: String,
    /// 解开以后要起的那个文件，相对路径，已经去掉 `./`
    pub cmd: PathBuf,
    /// 小写的十六进制
    pub sha256: Option<String>,
    pub args: Vec<String>,
    pub env: Env,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackageDist {
    pub package: String,
    pub args: Vec<String>,
    pub env: Env,
}

impl RegistryDocument {
    /// 一条坏的只丢那一条，写进 `skipped`。
    pub fn parse(v: &Value) -> Result<RegistryDocument, String> {
        let o = Obj::new(v, "注册表")?;
        let version = o.need("version")?;
        if version.split('.').next() != Some("1") {
            return Err(format!("注册表的版本是 {:?}，这里只认 1.x", cut_chars(&version, 20)));
        }
        let list = o.get("agents").and_then(Value::as_array).ok_or("注册表里没有 agents 数组")?;
        let (mut agents, mut skipped) = (Vec::<RegistryAgent>::new(), vec![]);
        for (i, a) in list.iter().enumerate() {
            match RegistryAgent::parse(a) {
                Ok(a) if agents.iter().any(|b| b.id == a.id) => skipped.push(format!("{}：前面有同名的", a.id)),
                Ok(a) => agents.push(a),
                Err(e) => skipped.push(format!("第 {} 个：{e}", i + 1)),
            }
        }
        if agents.is_empty() {
            return Err("注册表里一个能用的代理都没有".into());
        }
        Ok(RegistryDocument {
            version,
            agents,
            extensions: o.get("extensions").and_then(Value::as_array).cloned().unwrap_or_default(),
            skipped,
        })
    }

    pub fn get(&self, id: &str) -> Option<&RegistryAgent> {
        self.agents.iter().find(|a| a.id == id)
    }
}

impl RegistryAgent {
    fn parse(v: &Value) -> Result<RegistryAgent, String> {
        let o = Obj::new(v, "这一条")?;
        let id = o.need("id")?;
        if !id_ok(&id) {
            return Err(format!("id {:?} 不合规矩", cut_chars(&id, 80)));
        }
        let more = || -> Result<RegistryAgent, String> {
            let version = o.need("version")?;
            if !version_ok(&version) {
                return Err(format!("version {:?} 不合规矩", cut_chars(&version, 80)));
            }
            Ok(RegistryAgent {
                id: id.clone(),
                name: clean(&o.need("name")?, 64),
                version,
                description: o.str("description")?.unwrap_or_default(),
                repository: o.str("repository")?,
                website: o.str("website")?,
                authors: o.list("authors")?.unwrap_or_default(),
                license: o.str("license")?,
                license_url: o.str("license_url")?,
                icon: o.str("icon")?,
                distribution: Distribution::parse(o.get("distribution").ok_or("缺 distribution")?)?,
            })
        };
        more().map_err(|e| format!("{id}：{e}"))
    }
}

impl Distribution {
    fn parse(v: &Value) -> Result<Distribution, String> {
        let o = Obj::new(v, "distribution")?;
        let mut d = Distribution::default();
        if let Some(b) = o.get("binary") {
            for (k, t) in b.as_object().ok_or("binary 不是一个对象")? {
                match BinaryTarget::parse(t) {
                    Ok(t) => drop(d.binary.insert(k.clone(), t)),
                    Err(e) => drop(d.refused.insert(k.clone(), e)),
                }
            }
        }
        for (k, npm) in [("npx", true), ("uvx", false)] {
            match o.get(k).map(|p| PackageDist::parse(p, npm)) {
                None => {}
                Some(Ok(p)) if npm => d.npx = Some(p),
                Some(Ok(p)) => d.uvx = Some(p),
                Some(Err(e)) => drop(d.refused.insert(k.into(), e)),
            }
        }
        Ok(d)
    }

    /// 这几个平台键里头一个有的。
    fn target(&self, platforms: &[String]) -> Option<&BinaryTarget> {
        platforms.iter().find_map(|p| self.binary.get(p))
    }
}

impl BinaryTarget {
    fn parse(v: &Value) -> Result<BinaryTarget, String> {
        let o = Obj::new(v, "这个平台的 binary")?;
        let archive = o.need("archive")?;
        https_ok(&archive)?;
        let cmd = inside(&o.need("cmd")?)?;
        if cmd.as_os_str().is_empty() {
            return Err("cmd 没有写是哪个文件".into());
        }
        let sha256 = o.str("sha256")?.map(|s| s.to_ascii_lowercase());
        if sha256.as_ref().is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err("sha256 不是 64 位十六进制".into());
        }
        Ok(BinaryTarget {
            archive,
            cmd,
            sha256,
            args: o.args("args")?.unwrap_or_default(),
            env: o.env()?,
        })
    }
}

impl PackageDist {
    fn parse(v: &Value, npm: bool) -> Result<PackageDist, String> {
        let o = Obj::new(v, "npx、uvx")?;
        let package = o.need("package")?;
        package_ok(&package, npm)?;
        Ok(PackageDist {
            package,
            args: o.args("args")?.unwrap_or_default(),
            env: o.env()?,
        })
    }
}

/// 外面来的字要给人看：去掉控制字符，太长的截短。
fn clean(s: &str, max: usize) -> String {
    cut_chars(&s.replace(char::is_control, " "), max)
}

/// 本机能用的平台键，先用前面的。
pub fn platforms() -> Vec<String> {
    platform_keys(std::env::consts::OS, std::env::consts::ARCH, cfg!(target_env = "musl"))
}

/// musl 的程序不挑系统的 C 库，glibc 的系统上也能跑；反过来不行。
pub fn platform_keys(os: &str, arch: &str, musl: bool) -> Vec<String> {
    let os = if os == "macos" { "darwin" } else { os };
    match (os, musl) {
        ("linux", true) => vec![format!("linux-{arch}-musl")],
        ("linux", false) => vec![format!("linux-{arch}"), format!("linux-{arch}-musl")],
        _ => vec![format!("{os}-{arch}")],
    }
}

// ───────────── 联网、缓存

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub secs: u64,
    pub bytes: u64,
}

/// 从网上拿东西。测试里换成假的，不联网。
pub trait RegistryFetcher: Send + Sync {
    /// 把 `url` 的内容写进 `to`（空文件）。
    fn fetch(&self, url: &str, to: &File, max: Limits) -> Result<(), String>;
}

/// 用系统的 `curl`。
pub struct CurlFetcher;

/// 固定的参数：不读 `~/.curlrc`（里面可能关掉了证书检查），只走 https（转去的地方也是），限时限量。
fn curl_args(url: &str, max: Limits) -> Vec<String> {
    let mut a: Vec<String> = ["-q", "--proto", "=https", "--tlsv1.2", "-fsSL", "--globoff"].map(String::from).to_vec();
    a.extend(["--max-time".into(), max.secs.to_string(), "--max-filesize".into(), max.bytes.to_string()]);
    a.extend(["--url".into(), url.into()]);
    a
}

impl RegistryFetcher for CurlFetcher {
    fn fetch(&self, url: &str, to: &File, max: Limits) -> Result<(), String> {
        let sys = Path::new("/usr/bin/curl");
        let mut cmd = Command::new(if proc::is_exec(sys) { sys } else { Path::new("curl") });
        cmd.args(curl_args(url, max))
            .stdin(Stdio::null())
            .stdout(to.try_clone().map_err(|e| e.to_string())?)
            .stderr(Stdio::piped());
        let child = proc::alone(|| cmd.spawn()).map_err(|e| format!("起不了 curl：{e}"))?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(format!("curl 没成（{}）：{}", out.status, clean(why.trim(), 300)));
        }
        Ok(())
    }
}

/// 下到一个新文件里，读的位置在开头。网址、大小在这里查，换了哪个 `fetch` 都一样。
fn download(fetch: &dyn RegistryFetcher, url: &str, to: &Path, max: Limits) -> Result<File, String> {
    https_ok(url)?;
    let mut f = new_file(to, 0o600).map_err(|e| format!("建不了临时文件：{e}"))?;
    fetch.fetch(url, &f, max)?;
    if f.metadata().map_err(|e| e.to_string())?.len() > max.bytes {
        return Err(format!("超过 {} MiB，不要", max.bytes >> 20));
    }
    f.rewind().map_err(|e| e.to_string())?;
    Ok(f)
}

/// 只新建，不打开已有的：名字被人换成符号链接也写不到别处。
fn new_file(p: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create_new(true).mode(mode).open(p)
}

/// 数据目录里的一个临时文件夹，丢掉时连里面的一起删。上次被强杀留下的，下次新建时顺手删。
struct Scratch(PathBuf);

impl Scratch {
    const PREFIX: &str = ".registry-tmp-";

    fn new(dir: &Path) -> io::Result<Scratch> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // 数据目录自己可以是人放的符号链接
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        for e in fs::read_dir(dir)?.flatten() {
            let pid = e
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix(Self::PREFIX)?.split('-').next()?.parse::<i32>().ok());
            if pid.is_some_and(|p| p > 0 && matches!(reap::look(p), Look::Gone)) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
        let p = dir.join(format!("{}{}-{}", Self::PREFIX, std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        DirBuilder::new().mode(0o700).create(&p)?;
        Ok(Scratch(p))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 要有这个文件夹，没有就建成只有本人能进的。是符号链接的不用。
fn private_dir(p: &Path) -> io::Result<()> {
    if fs::symlink_metadata(p).is_err() {
        DirBuilder::new().mode(0o700).create(p)?;
    }
    if !fs::symlink_metadata(p)?.is_dir() {
        return Err(io::Error::other(format!("{} 不是普通的文件夹（是符号链接？）", p.display())));
    }
    Ok(())
}

/// 读一个不大的普通文件。没有是 `None`；是管道之类的、太大的报错。
fn read_small(p: &Path, max: u64, flags: libc::c_int) -> io::Result<Option<Vec<u8>>> {
    // O_NONBLOCK：是管道时不卡在打开上
    let f = match OpenOptions::new().read(true).custom_flags(flags | libc::O_NONBLOCK).open(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        f => f?,
    };
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("不是普通文件"));
    }
    let mut out = vec![];
    f.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(io::Error::other(format!("超过 {} KiB", max >> 10)));
    }
    Ok(Some(out))
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// 存在本机的那份注册表。
#[derive(Debug, Clone, PartialEq)]
pub struct Cached {
    /// 什么时候拿的，Unix 秒
    pub fetched_at: u64,
    pub doc: RegistryDocument,
}

impl Cached {
    /// 没有是 `Ok(None)`。不联网。
    pub fn load(dir: &Path) -> Result<Option<Cached>, String> {
        let read = || -> Result<Option<Cached>, String> {
            // 外面包的那层也占一点
            let max = REGISTRY_LIMITS.bytes + 4096;
            let Some(b) = read_small(&dir.join(CACHE), max, libc::O_NOFOLLOW).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
            let fetched_at = v["fetched_at"].as_u64().ok_or("缺 fetched_at")?;
            let doc = RegistryDocument::parse(&v["registry"])?;
            Ok(Some(Cached { fetched_at, doc }))
        };
        read().map_err(|e| format!("注册表的缓存 {CACHE} 用不了：{e}"))
    }

    /// 比现在还晚的（改过时钟）算旧的。
    pub fn fresh(&self, now: u64) -> bool {
        now.checked_sub(self.fetched_at).is_some_and(|age| age < TTL_SECS)
    }
}

/// 要一份注册表：缓存没过期就用它，不联网；过期了去拿新的存下来；拿不到接着用旧的；旧的也没有是 `None`。
pub fn refresh(dir: &Path, fetch: &dyn RegistryFetcher, now: u64, log: &Log) -> Option<Cached> {
    refresh_now(dir, fetch, now, false, log).0
}

/// 刷新官方注册表缓存。`force == false` 时遵循 24 小时 TTL；`force == true` 时主动联网拉取（失败则降级保留旧缓存并返回错误说明）。
pub fn refresh_now(dir: &Path, fetch: &dyn RegistryFetcher, now: u64, force: bool, log: &Log) -> (Option<Cached>, Option<String>) {
    let old = Cached::load(dir).unwrap_or_else(|e| {
        log(&e);
        None
    });
    if !force && old.as_ref().is_some_and(|c| c.fresh(now)) {
        return (old, None);
    }
    let get = || -> Result<Cached, String> {
        let tmp = Scratch::new(dir).map_err(|e| e.to_string())?;
        let mut body = vec![];
        let mut f = download(fetch, REGISTRY_URL, &tmp.0.join("download"), REGISTRY_LIMITS)?;
        f.read_to_end(&mut body).map_err(|e| e.to_string())?;
        let raw: Value = serde_json::from_slice(&body).map_err(|e| format!("不是 JSON：{e}"))?;
        // 看得懂的才换掉旧的
        let doc = RegistryDocument::parse(&raw)?;
        let save = || -> io::Result<()> {
            let p = tmp.0.join("cache");
            let mut f = new_file(&p, 0o600)?;
            f.write_all(json!({"fetched_at": now, "url": REGISTRY_URL, "registry": raw}).to_string().as_bytes())?;
            f.sync_data()?;
            fs::rename(&p, dir.join(CACHE))
        };
        save().map_err(|e| format!("存不下来：{e}"))?;
        Ok(Cached { fetched_at: now, doc })
    };
    match get() {
        Ok(c) => {
            log(&format!("拿到了新的 ACP 注册表：{} 个代理", c.doc.agents.len()));
            (Some(c), None)
        }
        Err(e) => {
            log(&format!("拿不到 ACP 注册表（{e}），{}", if old.is_some() { "接着用旧的" } else { "先不用它" }));
            (old, Some(e))
        }
    }
}

/// 读现有 `agents.json` 为 JSON 对象（不存在时返回空对象 `{}`）。
pub fn read_agents_raw(path: &Path) -> Result<Map<String, Value>, String> {
    let Some(b) = read_small(path, 1 << 20, 0).map_err(|e| format!("读不了 {}：{e}", path.display()))? else {
        return Ok(Map::new());
    };
    let v: Value = serde_json::from_slice(&b).map_err(|e| format!("{} 不是合法 JSON：{e}", path.display()))?;
    v.as_object().cloned().ok_or_else(|| format!("{} 顶层不是 JSON 对象", path.display()))
}

/// 原子写回 `agents.json`（临时文件 `0o600` + `sync_data` + `rename`）。
pub fn write_agents_file(path: &Path, doc: &Value) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|e| format!("建不了目录 {}：{e}", parent.display()))?;
    let tmp = parent.join(format!(".agents-tmp-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let bytes = serde_json::to_vec_pretty(doc).map_err(|e| format!("序列化 {AGENTS} 失败：{e}"))?;
    let write = || -> io::Result<()> {
        let mut f = new_file(&tmp, 0o600)?;
        f.write_all(&bytes)?;
        f.write_all(b"\n")?;
        f.sync_data()?;
        fs::rename(&tmp, path)
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写不进 {}：{e}", path.display()));
    }
    Ok(())
}

// ───────────── 人自己写的 agents.json

/// `agents.json` 里的一条：加一个自己的代理，或者改、停用同名的（内置的、注册表里的都行）。没写的照原来的。
#[derive(Debug, Clone, PartialEq)]
pub struct LocalAgent {
    pub id: String,
    pub enabled: bool,
    pub name: Option<String>,
    /// 只写名字的在 `PATH` 里找，否则是完整路径（`~/` 已经换掉）
    pub command: Option<String>,
    /// 换掉原来的参数（`npx -y 包名` 那几个不算）
    pub args: Option<Vec<String>>,
    /// 接在参数后面
    pub extra_args: Vec<String>,
    pub env: Env,
}

#[derive(Debug, Clone, Default)]
pub struct Local {
    /// 用户显式保存的默认代理名；不写或为 `null` 时是 `None`（绝不隐式假设首项为默认）
    pub default_backend: Option<String>,
    /// 缓存旧了就在后台去拿新的注册表。不写就不联网
    pub refresh: bool,
    /// 注册表里的全列出来，不只是装好的和点名的
    pub all: bool,
    /// 号，和它那一条；写得不对的是为什么
    pub agents: Vec<(String, Result<LocalAgent, String>)>,
}

impl Local {
    /// 第二个返回值是要告诉人的：不认识的字段、没法用的条目。
    pub fn parse(v: &Value) -> Result<(Local, Vec<String>), String> {
        let o = Obj::new(v, AGENTS)?;
        let mut warn = vec![];
        let mut odd = |o: &Obj, at: &str, known: &[&str]| {
            for k in o.0.keys().filter(|k| !known.contains(&k.as_str())) {
                warn.push(format!("{at}有不认识的字段 {:?}", cut_chars(k, 40)));
            }
        };
        odd(&o, "", &["default_backend", "registry", "agents"]);
        let mut l = Local::default();
        let mut bad = vec![];
        if let Some(def) = o.str("default_backend")? {
            if id_ok(&def) {
                l.default_backend = Some(def);
            } else {
                bad.push(format!("default_backend {:?} 不合规矩，忽略", cut_chars(&def, 80)));
            }
        }
        if let Some(r) = o.get("registry") {
            let r = Obj::new(r, "registry")?;
            odd(&r, "registry 里", &["refresh", "all"]);
            (l.refresh, l.all) = (r.flag("refresh", false)?, r.flag("all", false)?);
        }
        let list = o.get("agents").map(|a| a.as_array().ok_or("agents 不是数组")).transpose()?;
        for (i, a) in list.into_iter().flatten().enumerate() {
            let at = format!("第 {} 个代理", i + 1);
            let id = match Obj::new(a, &at).and_then(|o| o.need("id")) {
                Ok(id) if id_ok(&id) => id,
                Ok(id) => {
                    bad.push(format!("{at}的 id {:?} 不合规矩，不用", cut_chars(&id, 80)));
                    continue;
                }
                Err(e) => {
                    bad.push(format!("{at}不能用：{e}"));
                    continue;
                }
            };
            odd(
                &Obj(a.as_object().unwrap()),
                &format!("{id} "),
                &["id", "enabled", "name", "command", "args", "extra_args", "env"],
            );
            let one = LocalAgent::parse(&id, a);
            if let Err(e) = &one {
                bad.push(format!("{id} 不能用：{e}"));
            }
            if l.agents.iter().any(|(k, _)| *k == id) {
                bad.push(format!("{id} 写了不止一条，用后一条"));
                l.agents.retain(|(k, _)| *k != id);
            }
            l.agents.push((id, one));
        }
        warn.extend(bad);
        Ok((l, warn))
    }

    pub fn get(&self, id: &str) -> Option<&Result<LocalAgent, String>> {
        self.agents.iter().find(|(k, _)| k == id).map(|(_, a)| a)
    }
}

impl LocalAgent {
    pub fn parse(id: &str, v: &Value) -> Result<LocalAgent, String> {
        let o = Obj::new(v, "这一条")?;
        let mut command = o.str("command")?;
        if let Some(c) = &mut command {
            plain("command", c)?;
            if let Some(rest) = c.strip_prefix("~/") {
                let home = std::env::var("HOME").map_err(|_| "command 用了 ~，可是没有 HOME")?;
                *c = format!("{}/{rest}", home.trim_end_matches('/'));
            }
            if c.is_empty() || (c.contains('/') && !c.starts_with('/')) {
                return Err("command 要么只写名字（在 PATH 里找），要么写完整路径".into());
            }
        }
        Ok(LocalAgent {
            id: id.into(),
            enabled: o.flag("enabled", true)?,
            name: o.str("name")?.map(|n| clean(&n, 64)).filter(|n| !n.trim().is_empty()),
            command,
            args: o.args("args")?,
            extra_args: o.args("extra_args")?.unwrap_or_default(),
            env: o.env()?,
        })
    }

    /// 参数：写了 `args` 的用它，没写的用 `own`，后面接上 `extra_args`。
    fn argv(&self, own: &[String]) -> Vec<String> {
        self.args.as_deref().unwrap_or(own).iter().chain(&self.extra_args).cloned().collect()
    }

    /// 改一个后端。
    pub(crate) fn put(&self, b: &mut Backend) {
        if let Some(n) = &self.name {
            b.title = n.clone();
        }
        if let Some(c) = &self.command {
            if b.inside {
                // 换成了人指的程序：不在插件里跑了，和别的外部代理一样起
                let out = blank(&b.name);
                (b.inside, b.open, b.login) = (out.inside, out.open, out.login);
            }
            let path = c.starts_with('/');
            b.bin = path.then(|| c.into());
            b.bins = if path { vec![] } else { vec![c.clone()] };
            b.missing = format!("找不到 {c}：看看 {AGENTS} 里 {} 的 command", self.id);
        }
        b.args = self.argv(&b.args);
        b.extra.env.put(&self.env);
    }
}

// ───────────── 挑怎么起

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// 数据目录的 `bin/` 里装好的
    Installed,
    /// `PATH` 里有的
    Path,
    Npx,
    Uvx,
}

/// 起它要的全部。
#[derive(Debug, Clone, PartialEq)]
pub struct Launch {
    pub via: Via,
    pub bin: PathBuf,
    pub args: Vec<String>,
    pub env: Env,
}

/// 现在起不了：缺什么。`Display` 是给人看的办法。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Missing {
    pub title: String,
    pub id: String,
    pub binary: Option<NotInstalled>,
    /// 装了哪个也能起：`npx`、`uvx`
    pub runtimes: Vec<&'static str>,
    /// 别的缘故：没过检查的、没有本机这个平台的
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NotInstalled {
    pub archive: String,
    pub sha256: Option<String>,
    /// 解开到这里
    pub dir: PathBuf,
    /// 解开以后要有的那个文件
    pub cmd: PathBuf,
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}（{}）现在起不了。", self.title, self.id)?;
        for r in &self.runtimes {
            let how = if *r == "npx" { "装 Node.js 就有" } else { "装 uv 就有" };
            write!(f, "找不到 {r}：{how}，装好再发一次。")?;
        }
        if let Some(b) = &self.binary {
            let sum = b.sha256.as_ref().map_or("注册表没给校验和，自己确认来源".into(), |s| format!("sha256 是 {s}"));
            write!(
                f,
                "程序还没装：下载 {}（{sum}），解开到 {}，里面要有 {}。",
                b.archive,
                b.dir.display(),
                b.cmd.display()
            )?;
        }
        for n in &self.notes {
            write!(f, "{n}。")?;
        }
        write!(f, "已经有别的装法的，在 {AGENTS} 里给它写 command")
    }
}

/// 这些名字 `PATH` 里有也不能算数：是解释器，不是那个代理。
const NOT_AGENTS: &[&str] = &[
    "node", "npx", "bun", "deno", "python", "python3", "uv", "uvx", "ruby", "java", "sh", "bash", "zsh", "env",
];

/// 判断程序名是否属于解释器等非代理黑名单。
pub fn is_not_agent(name: &str) -> bool {
    NOT_AGENTS.contains(&name)
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Installed => "installed",
            Via::Path => "path",
            Via::Npx => "npx",
            Via::Uvx => "uvx",
        }
    }
}

impl RegistryAgent {
    /// 按先后挑：装好的 → `PATH` 里有的 → `npx` → `uvx`。只看本机有什么，不下载、不运行。
    /// `path` 是要找的 `PATH`；`local` 是 `agents.json` 里改它的那一条。
    pub fn resolve(&self, dir: &Path, platforms: &[String], path: &str, local: Option<&LocalAgent>) -> Result<Launch, Box<Missing>> {
        let d = &self.distribution;
        let mut no = Missing {
            title: self.name.clone(),
            id: self.id.clone(),
            ..Missing::default()
        };
        let launch = |via, bin, lead: &[&str], args: &[String], env: &Env| {
            let mut l = Launch {
                via,
                bin,
                args: lead.iter().map(|s| s.to_string()).collect(),
                env: env.clone(),
            };
            l.args.extend(local.map_or_else(|| args.to_vec(), |o| o.argv(args)));
            if let Some(o) = local {
                l.env.put(&o.env);
            }
            l
        };
        if let Some(t) = d.target(platforms) {
            match self.installed(dir, t) {
                Ok(Some(bin)) => return Ok(launch(Via::Installed, bin, &[], &t.args, &t.env)),
                Ok(None) => {}
                Err(e) => no.notes.push(e),
            }
            if let Some(bin) = t.on_path(path) {
                return Ok(launch(Via::Path, bin, &[], &t.args, &t.env));
            }
            no.binary = Some(NotInstalled {
                archive: t.archive.clone(),
                sha256: t.sha256.clone(),
                dir: self.home(dir).join(&self.version),
                cmd: t.cmd.clone(),
            });
        }
        for (name, via, dist, lead) in [("npx", Via::Npx, &d.npx, &["-y"][..]), ("uvx", Via::Uvx, &d.uvx, &[])] {
            let Some(p) = dist else { continue };
            match proc::find_in_path(name, path) {
                Some(bin) => return Ok(launch(via, bin, &[lead, &[&p.package]].concat(), &p.args, &p.env)),
                None => no.runtimes.push(name),
            }
        }
        let here = platforms.iter().map(String::as_str).chain(["npx", "uvx"]);
        no.notes
            .extend(here.filter_map(|k| Some(format!("注册表里 {k} 那一项没过检查：{}", d.refused.get(k)?))));
        if no.binary.is_none() && no.runtimes.is_empty() && no.notes.is_empty() {
            no.notes.push(format!("它没有给 {} 的版本", platforms.join("、")));
        }
        Err(Box::new(no))
    }

    fn home(&self, dir: &Path) -> PathBuf {
        dir.join("bin").join(&self.id)
    }

    /// 装好的可执行文件。先看注册表现在的版本；它出了新版、还没装的，接着用装得最晚的那个。
    /// `Err`：有，可是经符号链接指到外面去了。
    pub(crate) fn installed(&self, dir: &Path, t: &BinaryTarget) -> Result<Option<PathBuf>, String> {
        let Ok(home) = dir.canonicalize().map(|d| self.home(&d)) else {
            return Ok(None);
        };
        let mut old: Vec<(SystemTime, String)> = fs::read_dir(&home)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name().into_string().ok()?)))
            .filter(|(_, n)| version_ok(n) && *n != self.version)
            .collect();
        old.sort();
        let mut out = Ok(None);
        for v in std::iter::once(&self.version).chain(old.iter().rev().map(|(_, n)| n)) {
            let base = home.join(v);
            let Ok(real) = base.join(&t.cmd).canonicalize() else { continue };
            if !real.starts_with(&base) {
                out = Err(format!("{} 里的 {} 指到了目录外面，不用", base.display(), t.cmd.display()));
            } else if proc::is_exec(&real) {
                return Ok(Some(real));
            }
        }
        out
    }
}

impl BinaryTarget {
    /// `PATH` 里有没有同名的程序。
    pub(crate) fn on_path(&self, path: &str) -> Option<PathBuf> {
        let name = self.cmd.file_name().and_then(OsStr::to_str).filter(|n| !NOT_AGENTS.contains(n))?;
        proc::find_in_path(name, path)
    }
}

impl Distribution {
    pub(crate) fn target_for(&self, platforms: &[String]) -> Option<&BinaryTarget> {
        self.target(platforms)
    }
}

// ───────────── 变成后端

/// `agents.json`、注册表给一个后端添的。内置的是空的。
#[derive(Clone, Default)]
pub struct Extra {
    /// 另设的环境变量
    pub env: Env,
    /// 注册表里的：到起的时候才按那时的 `PATH` 挑怎么起
    pub dist: Option<Arc<Dist>>,
}

/// 注册表里的一个代理，起的时候现读缓存：后台刚拿到新的注册表，不用重启插件。
pub struct Dist {
    dir: PathBuf,
    id: String,
    platforms: Vec<String>,
    /// 人点过名的，或者开了 `all`。不是的只许起装好的或本机 `PATH` 命中的（绝不自动起 `npx`/`uvx`）
    named: bool,
    /// 允许起本机 `PATH` 探测命中的同名二进制（非 `npx`/`uvx`）
    allow_path: bool,
    local: Option<LocalAgent>,
}

impl Dist {
    pub fn launch(&self, path: &str) -> Result<Launch, String> {
        let id = &self.id;
        let c = Cached::load(&self.dir)?
            .ok_or_else(|| format!("本机还没有 ACP 注册表，不知道 {id} 怎么起。请在代理管理中刷新官方注册表，或在 {AGENTS} 里给 {id} 写 command"))?;
        let a = c.doc.get(id);
        let a = a.ok_or_else(|| format!("ACP 注册表里没有能用的 {id}，{AGENTS} 里也没有给它写 command"))?;
        let l = a.resolve(&self.dir, &self.platforms, path, self.local.as_ref()).map_err(|m| m.to_string())?;
        let allowed = self.named || l.via == Via::Installed || (self.allow_path && l.via == Via::Path);
        if !allowed {
            return Err(format!(
                "装好的 {id} 不在了。要用 PATH 里的、经 npx 或 uvx 起，先在 {AGENTS} 里点名：{{\"id\": {id:?}}}"
            ));
        }
        Ok(l)
    }

    /// 给 [`Backend::find`] 用。参数跟着挑中的那种走，可引擎只会拿后端里写死的 `args`：
    /// 这里把它夹在环境变量里带出去，[`open`] 再取出来。
    pub fn find(&self, path: &str) -> Result<(PathBuf, Vec<(String, String)>), String> {
        let l = self.launch(path)?;
        let mut env = l.env.0;
        env.push((ARGV.into(), json!(l.args).to_string()));
        Ok((l.bin, env))
    }
}

/// 起注册表里的代理：换上 [`Dist::find`] 带来的参数，别的和内置的一样。
pub fn open(mut o: Open) -> Result<Box<dyn Driver>, String> {
    if let Some(i) = o.env.iter().position(|(k, _)| k == ARGV) {
        o.args = serde_json::from_str(&o.env.remove(i).1).map_err(|e| format!("参数读不回来：{e}"))?;
    }
    acp::open(o)
}

/// 本机存着的注册表加上 `agents.json`。
#[derive(Default)]
pub struct Catalog {
    dir: PathBuf,
    platforms: Vec<String>,
    pub local: Local,
    pub registry: Vec<RegistryAgent>,
    pub registry_fetched_at: Option<u64>,
}

impl Catalog {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn platforms(&self) -> &[String] {
        &self.platforms
    }

    /// 读数据目录里的缓存，和 `agents` 这个文件。不联网。
    /// `agents.json` 整个读不懂的，当作没写，注册表也不用：分不清人停用了哪些。
    pub fn load(dir: &Path, agents: &Path, log: &Log) -> Catalog {
        let mut c = Catalog {
            dir: dir.into(),
            platforms: platforms(),
            ..Catalog::default()
        };
        let read = || -> Result<Local, String> {
            let Some(b) = read_small(agents, 1 << 20, 0).map_err(|e| e.to_string())? else {
                return Ok(Local::default());
            };
            let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
            let (l, warn) = Local::parse(&v)?;
            warn.iter().for_each(|w| log(&format!("{AGENTS}：{w}")));
            Ok(l)
        };
        match read() {
            Ok(l) => c.local = l,
            Err(e) => {
                log(&format!("{} 用不了（{e}），只用内置兜底代理", agents.display()));
                return c;
            }
        }
        match Cached::load(dir) {
            Ok(None) => {}
            Ok(Some(r)) => {
                if !r.doc.skipped.is_empty() {
                    log(&format!("ACP 注册表里有几个不用：{}", cut_chars(&r.doc.skipped.join("；"), 1000)));
                }
                c.registry_fetched_at = Some(r.fetched_at);
                c.registry = r.doc.agents;
            }
            Err(e) => log(&e),
        }
        c
    }

    /// 照插件的环境变量来。`agents.json` 里开了 `registry.refresh`、缓存又旧了的，另开一个线程去拿新的，这里不等。
    pub fn from_env(log: &Log) -> Catalog {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let Some(dir) = var("FINYARD_DATA_DIR") else { return Catalog::default() };
        let c = Self::load(&dir, &var("FINYARD_ACP_AGENTS_FILE").unwrap_or_else(|| dir.join(AGENTS)), log);
        if c.local.refresh {
            let log = log.clone();
            let job = move || drop(refresh(&dir, &CurlFetcher, now_secs(), &log));
            let _ = std::thread::Builder::new().name("finyard-acp-registry".into()).spawn(job);
        }
        c
    }

    /// 按 `agents.json` 改基础后端列表（例如末尾兜底 `freehand`）：停用的去掉，写得不对的留着名字、说清为什么起不了。
    pub fn overlay(&self, all: Vec<Backend>) -> Vec<Backend> {
        let one = |mut b: Backend| match self.local.get(&b.name) {
            None => Some(b),
            Some(Err(why)) => Some(broken(&b.name, why)),
            Some(Ok(l)) if !l.enabled => None,
            Some(Ok(l)) => {
                l.put(&mut b);
                if l.command.is_some() {
                    b.source = crate::backend::SourceKind::Custom;
                    b.via = Some("custom".into());
                }
                Some(b)
            }
        };
        all.into_iter().filter_map(one).collect()
    }

    /// 构造一个带 `allow_path` 控制的注册表/本地合并后端（供三源目录合并使用）。
    pub(crate) fn get_with_path(&self, id: &str, allow_path: bool) -> Option<Backend> {
        let local = match self.local.get(id) {
            Some(Err(why)) => return Some(broken(id, why)),
            Some(Ok(l)) if !l.enabled => return None,
            l => l.and_then(|l| l.as_ref().ok()),
        };
        let known = self.registry.iter().find(|a| a.id == id);
        if local.is_none() && known.is_none() {
            return None;
        }
        let mut b = blank(id);
        if let Some(a) = known {
            b.title = a.name.clone();
            b.source = crate::backend::SourceKind::Registry;
            if let Some(at) = a.repository.as_ref().or(a.website.as_ref()) {
                b.login = format!("{} 没登录：照 {} 说的登录，再发一次", a.name, clean(at, 200));
            }
        }
        match local.filter(|l| l.command.is_some()) {
            // 人自己给了程序：参数、环境变量没写的照注册表里的
            Some(l) => {
                b.source = crate::backend::SourceKind::Custom;
                b.via = Some("custom".into());
                if let Some(d) = known.map(|a| &a.distribution) {
                    let own = d.target(&self.platforms).map(|t| (&t.args, &t.env));
                    let own = own.or_else(|| d.npx.as_ref().or(d.uvx.as_ref()).map(|p| (&p.args, &p.env)));
                    if let Some((args, env)) = own {
                        (b.args, b.extra.env) = (args.clone(), env.clone());
                    }
                }
                l.put(&mut b);
            }
            None => {
                if let Some(n) = local.and_then(|l| l.name.clone()) {
                    b.title = n;
                }
                b.open = open;
                b.extra.dist = Some(Arc::new(Dist {
                    dir: self.dir.clone(),
                    id: id.into(),
                    platforms: self.platforms.clone(),
                    named: local.is_some() || self.local.all,
                    allow_path,
                    local: local.cloned(),
                }));
            }
        }
        Some(b)
    }

    /// 合并外部代理并保持 `builtin_fallback`（`freehand`）永远排在末尾，总量不超过 [`MAX_BACKENDS`]。
    pub fn append(&self, all: &mut Vec<Backend>, log: &Log) {
        // 先把尾部兜底（builtin_fallback）暂存，外部代理排在其前，最后再放回末尾
        let mut fallbacks = vec![];
        let mut external = vec![];
        for b in all.drain(..) {
            if b.source == crate::backend::SourceKind::BuiltinFallback {
                fallbacks.push(b);
            } else {
                external.push(b);
            }
        }
        let max_ext = MAX_BACKENDS.saturating_sub(fallbacks.len());
        let installed = |a: &RegistryAgent| a.distribution.target(&self.platforms).map(|t| a.installed(&self.dir, t));
        let here = |a: &&RegistryAgent| self.local.all || matches!(installed(a), Some(Ok(Some(_))));
        let named = self.local.agents.iter().map(|(id, _)| id);
        let mut left = vec![];
        for id in named.chain(self.registry.iter().filter(here).map(|a| &a.id)) {
            if external.iter().any(|b| b.name == *id) || fallbacks.iter().any(|b| b.name == *id) || left.contains(id) {
                continue;
            }
            let Some(b) = self.get(id) else { continue };
            if external.len() < max_ext {
                external.push(b);
            } else {
                left.push(id.clone());
            }
        }
        if !left.is_empty() {
            log(&format!(
                "代理最多列 {MAX_BACKENDS} 个，这些没列：{}。要用哪个，在 {AGENTS} 里点名",
                left.join("、")
            ));
        }
        external.extend(fallbacks);
        *all = external;
    }

    /// 按号找一个不是内置的。停用了的、哪都没有的是 `None`。
    pub fn get(&self, id: &str) -> Option<Backend> {
        self.get_with_path(id, false)
    }
}

pub(crate) fn blank(id: &str) -> Backend {
    Backend {
        name: id.into(),
        title: id.into(),
        bins: vec![],
        bin: None,
        args: vec![],
        env_bins: vec![],
        missing: String::new(),
        login: format!("{id} 没登录：照它自己的说明在终端里登录，再发一次"),
        open: acp::open,
        inside: false,
        source: crate::backend::SourceKind::Custom,
        installed: false,
        enabled: true,
        bin_path: None,
        via: None,
        extra: Extra::default(),
    }
}

/// 留着名字，起的时候说为什么不行。
pub(crate) fn broken(id: &str, why: &str) -> Backend {
    Backend {
        missing: format!("{AGENTS} 里 {id} 那一条不能用：{why}"),
        ..blank(id)
    }
}

// ───────────── 安装

/// 把一个代理的程序包装到 `<dir>/bin/<id>/<版本>/`，返回可执行文件。只在明确要装的时候调，别处都不会替人调。
///
/// 先下到临时文件夹，核对 `sha256`，在那里解开、查完，再整个改名过去；半路不成，什么都不留下。
/// 注册表没给 `sha256` 的不装，除非 `allow_unverified`。装过了的直接返回，不再下。
pub fn install_binary(dir: &Path, agent: &RegistryAgent, platforms: &[String], allow_unverified: bool, fetch: &dyn RegistryFetcher) -> Result<PathBuf, String> {
    let id = &agent.id;
    let none = || match platforms.iter().find_map(|p| agent.distribution.refused.get(p)) {
        Some(why) => format!("{id} 的程序包没过检查：{why}"),
        None => format!("{id} 没有给 {} 的程序包", platforms.join("、")),
    };
    let t = agent.distribution.target(platforms).ok_or_else(none)?;
    if t.sha256.is_none() && !allow_unverified {
        return Err(format!("注册表没给 {id} 的 sha256，没法核对，不装"));
    }
    let io = |e: io::Error| format!("装不了 {id}：{e}");
    let tmp = Scratch::new(dir).map_err(io)?;
    let home = agent.home(&dir.canonicalize().map_err(io)?);
    // 一层层看：哪一层是符号链接都不装
    private_dir(home.parent().unwrap()).and_then(|_| private_dir(&home)).map_err(io)?;
    let to = home.join(&agent.version);
    let done = |to: &Path| to.join(&t.cmd).canonicalize().ok().filter(|p| p.starts_with(to) && proc::is_exec(p));
    if let Some(p) = done(&to) {
        return Ok(p);
    }
    let mut f = download(fetch, &t.archive, &tmp.0.join("download"), BINARY_LIMITS).map_err(|e| format!("下载 {id} 没成：{e}"))?;
    if let Some(want) = &t.sha256 {
        let got = sha256_hex(&mut f).map_err(io)?;
        if got != *want {
            return Err(format!("{id} 的 sha256 对不上，不装：注册表写的是 {want}，下到的是 {got}"));
        }
        f.rewind().map_err(io)?;
    }
    let tree = tmp.0.join("tree");
    let mut out = Tree::new(&tree).map_err(io)?;
    unpack(&mut f, t, &tmp.0, &mut out).map_err(|e| format!("{id} 的程序包不能用：{e}"))?;
    let bin = tree.join(&t.cmd);
    if !fs::symlink_metadata(&bin).is_ok_and(|m| m.is_file()) {
        return Err(format!("{id} 的程序包里没有 {}", t.cmd.display()));
    }
    // zip 不一定记着能不能执行
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).map_err(io)?;
    // 上次手工弄了一半的：没有能用的程序，换掉
    if fs::symlink_metadata(&to).is_ok() {
        fs::remove_dir_all(&to).map_err(io)?;
    }
    fs::rename(&tree, &to).map_err(io)?;
    done(&to).ok_or_else(|| format!("{id} 装完了却找不到 {}", t.cmd.display()))
}

/// 解开到的地方。里面从来不建符号链接，所以按名字往里写不会写到外面。
struct Tree {
    root: PathBuf,
    /// 还能写多少字节、多少个文件
    left: u64,
    files: usize,
}

impl Tree {
    fn new(root: &Path) -> io::Result<Tree> {
        DirBuilder::new().mode(0o700).create(root)?;
        Ok(Tree {
            root: root.into(),
            left: UNPACKED_MAX,
            files: FILES_MAX,
        })
    }

    fn dir(&mut self, name: &str) -> Result<(), String> {
        self.files = self.files.checked_sub(1).ok_or("里面的文件太多")?;
        let p = self.root.join(inside(name)?);
        DirBuilder::new().recursive(true).mode(0o700).create(p).map_err(|e| e.to_string())
    }

    fn file(&mut self, name: &str, exec: bool, size: u64, from: &mut dyn Read) -> Result<(), String> {
        self.left = self.left.checked_sub(size).ok_or("解开以后太大")?;
        let rel = inside(name)?;
        self.dir(rel.parent().and_then(Path::to_str).ok_or("有一个文件没有名字")?)?;
        let mut f = new_file(&self.root.join(&rel), if exec { 0o700 } else { 0o600 }).map_err(|e| format!("{}：{e}", rel.display()))?;
        match io::copy(&mut from.take(size), &mut f) {
            Ok(n) if n == size => Ok(()),
            Ok(_) => Err("没有下全，或者坏了".into()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// 按网址里的文件名认是哪种包：`.tar.gz`、`.tar.bz2`、`.zip`；都不是的当作程序本身。
fn unpack(f: &mut File, t: &BinaryTarget, tmp: &Path, out: &mut Tree) -> Result<(), String> {
    let url = t.archive.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase();
    let is = |ext: &[&str]| ext.iter().any(|e| url.ends_with(e));
    let whole = |f: &File| f.try_clone().map_err(|e| e.to_string());
    if is(&[".tar.gz", ".tgz"]) {
        return piped("gzip", whole(f)?, |r| untar(r, out));
    }
    if is(&[".tar.bz2", ".tbz2"]) {
        return piped("bzip2", whole(f)?, |r| untar(r, out));
    }
    if is(&[".zip"]) {
        return unzip(f, tmp, out);
    }
    // ELF、Mach-O（单架构、多架构）、脚本。.dmg、.pkg 之类的安装包、错误网页都挡在这里
    let mut head = [0u8; 4];
    f.read_exact(&mut head).and_then(|_| f.rewind()).map_err(|_| "下到的东西是空的")?;
    let known: [&[u8]; 4] = [b"\x7fELF", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"#!"];
    if !known.iter().any(|k| head.starts_with(k)) {
        return Err("不认识这种打包格式".into());
    }
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    out.file(t.cmd.to_str().ok_or("cmd 不是 UTF-8")?, true, size, f)
}

/// 经系统的 `gzip`、`bzip2` 解压着读。`f` 读完、它自己也说没问题，才算成。
fn piped(tool: &str, from: File, f: impl FnOnce(&mut dyn Read) -> Result<(), String>) -> Result<(), String> {
    let bin = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| proc::is_exec(p));
    let mut cmd = Command::new(bin.ok_or_else(|| format!("本机没有 {tool}，解不开"))?);
    cmd.arg("-dc").env_clear().stdin(from).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = proc::alone(|| cmd.spawn()).map_err(|e| format!("起不了 {tool}：{e}"))?;
    let mut out = child.stdout.take().unwrap();
    let mut r = f(&mut out);
    // 末尾补的零也读掉，它才走得到核对校验和那一步
    if r.is_ok() && io::copy(&mut (&mut out).take(16 << 20), &mut io::sink()).is_ok_and(|n| n == 16 << 20) {
        r = Err("末尾多出来一大截".into());
    }
    drop(out);
    if r.is_err() {
        let _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    r.and_then(|_| if ok { Ok(()) } else { Err("解压出错，包是坏的".into()) })
}

/// 读一个 tar。只要普通文件和文件夹；有链接、设备之类的整个不要。
fn untar(r: &mut dyn Read, out: &mut Tree) -> Result<(), String> {
    let text = |b: &[u8]| -> Result<String, String> {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8(b[..end].to_vec()).map_err(|_| "里面有不是 UTF-8 的文件名".into())
    };
    // 下一项的长名字，由它前面的一项给
    let mut long: Option<String> = None;
    loop {
        let mut h = [0u8; 512];
        match r.read_exact(&mut h) {
            // 有的 tar 没有结尾那两块零。是不是没下全，由解压的程序核对
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            r => r.map_err(|e| e.to_string())?,
        }
        if h.iter().all(|&b| b == 0) {
            return Ok(());
        }
        let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u64 }).sum();
        if tar_num(&h[148..156]) != Some(sum) {
            return Err("不是 tar，或者坏了".into());
        }
        let size = tar_num(&h[124..136]).ok_or("tar 里的大小读不懂")?;
        if size > UNPACKED_MAX {
            return Err("解开以后太大".into());
        }
        let mut data = (&mut *r).take(size.next_multiple_of(512));
        let kind = h[156];
        match kind {
            b'L' | b'x' => {
                if size > 64 << 10 {
                    return Err("文件名太长".into());
                }
                let mut b = vec![];
                data.read_to_end(&mut b).map_err(|e| e.to_string())?;
                b.truncate(size as usize);
                long = if kind == b'L' { Some(text(&b)?) } else { pax_path(&b)?.or(long) };
                continue;
            }
            b'0' | 0 | b'7' | b'5' => {
                let mut name = text(&h[..100])?;
                let prefix = text(&h[345..500])?;
                if h[257..263] == *b"ustar\0" && !prefix.is_empty() {
                    name = format!("{prefix}/{name}");
                }
                let name = long.take().unwrap_or(name);
                // 老的 tar 拿末尾的 / 表示文件夹
                if kind == b'5' || name.ends_with('/') {
                    out.dir(&name)?;
                } else {
                    let exec = tar_num(&h[100..108]).unwrap_or(0) & 0o111 != 0;
                    out.file(&name, exec, size, &mut data)?;
                }
            }
            // 全局说明、链接的长名字：用不着
            b'g' | b'K' => {}
            b'1' | b'2' => return Err(format!("里面有链接 {:?}，不装", cut_chars(&text(&h[..100])?, 100))),
            _ => return Err("里面有不是普通文件的东西，不装".into()),
        }
        io::copy(&mut data, &mut io::sink()).map_err(|e| e.to_string())?;
    }
}

/// tar 里的数：八进制的字，或者最高位是 1 的大端整数。
fn tar_num(b: &[u8]) -> Option<u64> {
    if b[0] & 0x80 != 0 {
        let first = (b[0] & 0x7f) as u64;
        return b[1..].iter().try_fold(first, |n, &c| n.checked_mul(256)?.checked_add(c as u64));
    }
    let s = std::str::from_utf8(b).ok()?.trim_matches(['\0', ' ']);
    if s.is_empty() { Some(0) } else { u64::from_str_radix(s, 8).ok() }
}

/// pax 说明里的 `path`。一条是「长度 名字=值\n」，长度连自己算在内。
fn pax_path(mut b: &[u8]) -> Result<Option<String>, String> {
    let mut out = None;
    while !b.is_empty() {
        let one = || -> Option<(&[u8], &[u8])> {
            let sp = b.iter().position(|&c| c == b' ')?;
            let n: usize = std::str::from_utf8(&b[..sp]).ok()?.parse().ok()?;
            Some((b.get(sp + 1..n)?.strip_suffix(b"\n")?, &b[n..]))
        };
        let (rec, rest) = one().ok_or("tar 里的说明读不懂")?;
        if let Some(p) = rec.strip_prefix(b"path=") {
            out = Some(String::from_utf8(p.to_vec()).map_err(|_| "里面有不是 UTF-8 的文件名")?);
        }
        b = rest;
    }
    Ok(out)
}

/// 读一个 zip，照末尾的目录来。压过的条目包成 gzip 交给系统的 `gzip` 解，长度和 CRC 由它核对。
fn unzip(f: &mut File, tmp: &Path, out: &mut Tree) -> Result<(), String> {
    const BAD: &str = "zip 没有下全，或者坏了";
    let le = |b: &[u8], at: usize, n: usize| -> Result<u64, String> {
        let b = b.get(at..at + n).ok_or(BAD)?;
        Ok(b.iter().rev().fold(0, |v, &c| v << 8 | c as u64))
    };
    let at = |f: &mut File, pos: u64, n: u64| -> Result<Vec<u8>, String> {
        let mut b = vec![];
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        f.take(n).read_to_end(&mut b).map_err(|e| e.to_string())?;
        if b.len() as u64 == n { Ok(b) } else { Err(BAD.into()) }
    };
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    // 末尾那条后面最多还有 64 KiB 的注释
    let n = len.min(22 + 0xffff);
    let tail = at(f, len - n, n)?;
    let end = tail.windows(4).rposition(|w| w == b"PK\x05\x06").ok_or(BAD)?;
    let end = &tail[end..];
    let (count, size, pos) = (le(end, 10, 2)?, le(end, 12, 4)?, le(end, 16, 4)?);
    if count == 0xffff || pos == 0xffff_ffff || size > 64 << 20 {
        return Err("zip 太大，不认".into());
    }
    let list = at(f, pos, size)?;
    let mut e = &list[..];
    for i in 0..count {
        if le(e, 0, 4)? != 0x0201_4b50 {
            return Err(BAD.into());
        }
        let (flags, how, crc) = (le(e, 8, 2)?, le(e, 10, 2)?, le(e, 16, 4)?);
        let (packed, size) = (le(e, 20, 4)?, le(e, 24, 4)?);
        let (name_len, rest) = (le(e, 28, 2)? as usize, (le(e, 30, 2)? + le(e, 32, 2)?) as usize);
        let (mode, head) = (le(e, 38, 4)? >> 16, le(e, 42, 4)?);
        let name = e.get(46..46 + name_len).ok_or(BAD)?;
        let name = std::str::from_utf8(name).map_err(|_| "里面有不是 UTF-8 的文件名")?;
        e = e.get(46 + name_len + rest..).ok_or(BAD)?;
        match mode & 0o170000 {
            0 | 0o100000 | 0o040000 => {}
            0o120000 => return Err(format!("里面有链接 {:?}，不装", cut_chars(name, 100))),
            _ => return Err("里面有不是普通文件的东西，不装".into()),
        }
        if name.ends_with('/') {
            out.dir(name)?;
            continue;
        }
        if flags & 1 != 0 || packed == 0xffff_ffff || size == 0xffff_ffff {
            return Err("里面有加了密的、太大的文件，不认".into());
        }
        let h = at(f, head, 30)?;
        if le(&h, 0, 4)? != 0x0403_4b50 {
            return Err(BAD.into());
        }
        let data = head + 30 + le(&h, 26, 2)? + le(&h, 28, 2)?;
        f.seek(SeekFrom::Start(data)).map_err(|e| e.to_string())?;
        let exec = mode & 0o111 != 0;
        match how {
            0 => out.file(name, exec, size, f)?,
            8 => {
                let p = tmp.join(format!("entry-{i}.gz"));
                let mut gz = || -> io::Result<File> {
                    let mut g = new_file(&p, 0o600)?;
                    g.write_all(b"\x1f\x8b\x08\0\0\0\0\0\0\xff")?;
                    io::copy(&mut f.take(packed), &mut g)?;
                    g.write_all(&[(crc as u32).to_le_bytes(), (size as u32).to_le_bytes()].concat())?;
                    g.rewind()?;
                    Ok(g)
                };
                let gz = gz().map_err(|e| e.to_string())?;
                piped("gzip", gz, |r| out.file(name, exec, size, r))?;
                let _ = fs::remove_file(&p);
            }
            _ => return Err("里面有不认识的压缩方式".into()),
        }
    }
    Ok(())
}

// ───────────── SHA-256

#[rustfmt::skip]
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// 一直读到头，算 SHA-256（FIPS 180-4），小写十六进制。依赖里没有现成的，又不想为它加一个。
pub fn sha256_hex(r: &mut dyn Read) -> io::Result<String> {
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let (mut len, mut buf) = (0u64, vec![]);
    loop {
        buf.clear();
        let n = r.take(64 << 10).read_to_end(&mut buf)?;
        len += n as u64;
        let last = n < 64 << 10;
        if last {
            // 补一个 1、若干个 0，最后八个字节是一共多少位
            buf.push(0x80);
            buf.resize((buf.len() + 8).next_multiple_of(64) - 8, 0);
            buf.extend((len * 8).to_be_bytes());
        }
        for block in buf.as_chunks::<64>().0 {
            let mut w = [0u32; 64];
            for (w, b) in w.iter_mut().zip(block.as_chunks::<4>().0) {
                *w = u32::from_be_bytes(*b);
            }
            for i in 16..64 {
                let (a, b) = (w[i - 15], w[i - 2]);
                let s0 = a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3);
                let s1 = b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let mut v = h;
            for i in 0..64 {
                let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
                let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
                let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
                let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
                let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
                v.rotate_right(1);
                v[4] = v[4].wrapping_add(t1);
                v[0] = t1.wrapping_add(s0).wrapping_add(maj);
            }
            for (h, v) in h.iter_mut().zip(v) {
                *h = h.wrapping_add(v);
            }
        }
        if last {
            return Ok(h.iter().map(|x| format!("{x:08x}")).collect());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_answers() {
        let sum = |b: &[u8]| sha256_hex(&mut &b[..]).unwrap();
        assert_eq!(sum(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sum(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let two = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(sum(two), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(sum(&vec![b'a'; 1_000_000]), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    /// 参数固定，网址单独一个参数；不读人的 `.curlrc`。
    #[test]
    fn curl_flags_are_fixed() {
        let want = "-q --proto =https --tlsv1.2 -fsSL --globoff --max-time 15 --max-filesize 2097152 --url https://x.test/a";
        assert_eq!(curl_args("https://x.test/a", REGISTRY_LIMITS).join(" "), want);
        for bad in [
            "http://x.test/a",
            "https://",
            "https:///a",
            "file:///etc/hosts",
            "-o/tmp/x",
            "https://x.test/a b",
            "https://x.test/\n",
        ] {
            assert!(https_ok(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn package_names() {
        for (s, npm) in [
            ("@agentclientprotocol/codex-acp@2.17.0", true),
            ("cline@3.0.77", true),
            ("fast-agent-acp==0.10.66", false),
            ("minion-code@0.1.44", false),
            ("tool[extra]>=1,<2", false),
        ] {
            assert_eq!(package_ok(s, npm), Ok(()), "{s}");
        }
        for (s, npm) in [
            ("--call=rm", true),
            ("-c", false),
            ("user/repo", true),
            ("@a/b/c", true),
            ("@a/../b", true),
            ("git+https://x.test/a", true),
            ("file:../x", true),
            ("./x", true),
            ("/x", false),
            ("a b", true),
            ("a/b", false),
            ("", true),
        ] {
            assert!(package_ok(s, npm).is_err(), "{s:?}");
        }
    }

    #[test]
    fn platform_names() {
        assert_eq!(platform_keys("macos", "aarch64", false), ["darwin-aarch64"]);
        assert_eq!(platform_keys("macos", "x86_64", false), ["darwin-x86_64"]);
        assert_eq!(platform_keys("linux", "x86_64", false), ["linux-x86_64", "linux-x86_64-musl"]);
        assert_eq!(platform_keys("linux", "aarch64", true), ["linux-aarch64-musl"]);
        assert_eq!(platform_keys("windows", "x86_64", false), ["windows-x86_64"]);
    }

    #[test]
    fn tar_numbers_and_pax() {
        assert_eq!(tar_num(b"0000644\0"), Some(0o644));
        assert_eq!(tar_num(b"     12 "), Some(10));
        assert_eq!(tar_num(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]), Some(256));
        assert_eq!(tar_num(&[0xff; 12]), None);
        assert_eq!(tar_num(b"99999999"), None);
        assert_eq!(pax_path(b"9 mtime=1\n").err().as_deref(), Some("tar 里的说明读不懂"));
        assert_eq!(pax_path(b"11 mtime=1\n12 path=a/b\n"), Ok(Some("a/b".into())));
        assert!(pax_path(b"999 path=a\n").is_err());
        assert!(pax_path(b"1 path=a\n").is_err());
    }
}
