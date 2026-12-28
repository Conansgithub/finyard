//! 核心能力 `host.worktree`：git 工作区的 4 个原子动作（列、建、看、删）。
//!
//! 只调本机的 `git`，不自己读写 `.git`。这里的函数都会等 `git` 跑完，核心在自己的工作线程上调，不在插件表线程上调。
//! 工作区号 `wt_id` 是规范化路径的哈希：跑代理的插件和管工作区的界面都用它认同一个工作区，谁也不另存一份路径对照表。
//! 说明见 `docs/protocol.md` 的「`host.worktree`」。

use crate::cmd::RunError;
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const CAP: &str = "host.worktree";
pub const METHODS: &[&str] = &["list", "create", "status", "remove"];
/// 路径最长多少字节。
pub const PATH_MAX: usize = 1024;
/// 分支名、起点最长多少字节。
pub const REF_MAX: usize = 200;
/// `list` 最多回多少个工作区，多的不回，`truncated` 为真。
pub const LIST_MAX: usize = 100;
/// 一次 `git` 最多跑多久。到点杀掉，回 `timeout`。
pub const GIT_TIMEOUT: Duration = Duration::from_secs(50);
/// 一次 `git` 的标准输出最多收多少字节。
const OUT_MAX: usize = 4 * 1024 * 1024;

/// 出错：`code` 是回给插件的 `err.code`，`text` 给人看。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub text: String,
}

fn e(code: &'static str, text: impl Into<String>) -> Error {
    Error { code, text: text.into() }
}

/// 工作区号：`wt-` 加规范化路径的 64 位 FNV-1a 哈希（16 位小写十六进制）。
///
/// 规范化：路径在就解开全部符号链接；不在就解开上一级再接上最后一段；都不行按原样。
/// 同一个目录不管经哪条符号链接说出来，号都一样；算法写死，跨版本、跨进程不变。
pub fn wt_id(path: &Path) -> String {
    let p = normalize(path);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in p.as_os_str().as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("wt-{h:016x}")
}

fn normalize(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    match (path.parent().and_then(|d| d.canonicalize().ok()), path.file_name()) {
        (Some(d), Some(n)) => d.join(n),
        _ => tidy(path),
    }
}

/// 去掉多写的 `/`、`.` 段和末尾的 `/`，别的不动（不碰磁盘）。
///
/// 末尾的 `/`、`/.` 不能留着去查「最后一段是不是符号链接」：系统见了它们就先跟过去，看到的是链接指着的文件夹。
fn tidy(path: &Path) -> PathBuf {
    path.components().collect()
}

/// 路径的字面检查：绝对路径，1 到 [`PATH_MAX`] 字节，没有控制字符，没有 `..`。返回去掉末尾 `/`、多写的 `.` 以后的（见 [`tidy`]）。
/// 插件给的路径都从这里进来，之后只用返回的这一个，不再碰原来的字。
pub fn check_path(s: &str) -> Result<PathBuf, Error> {
    if s.is_empty() || s.len() > PATH_MAX {
        return Err(e("bad_path", format!("路径要 1 到 {PATH_MAX} 字节")));
    }
    if s.chars().any(char::is_control) {
        return Err(e("bad_path", "路径里有控制字符"));
    }
    let p = Path::new(s);
    if !p.is_absolute() {
        return Err(e("bad_path", "要绝对路径"));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(e("bad_path", "路径里不能有 .."));
    }
    Ok(tidy(p))
}

/// 一个已经在的目录：字面检查过，最后一段不是符号链接，解开中间的符号链接以后是目录。返回解开以后的路径。
/// 之后的检查和交给 `git` 的都是解开以后的这一个，符号链接指到别处去的在后面「是不是登记的工作区」那一步被拒。
fn real_dir(s: &str, what: &str) -> Result<PathBuf, Error> {
    let p = check_path(s)?;
    match std::fs::symlink_metadata(&p) {
        Err(_) => return Err(e("not_found", format!("{what}不在：{s}"))),
        Ok(m) if m.file_type().is_symlink() => return Err(e("bad_path", format!("{what}是符号链接，不收：{s}"))),
        Ok(m) if !m.is_dir() => return Err(e("bad_path", format!("{what}不是文件夹：{s}"))),
        Ok(_) => {}
    }
    p.canonicalize().map_err(|x| e("bad_path", format!("{what}解不开：{x}")))
}

/// 仓库根（主工作区或任何一个工作区的根都行）。人可能经符号链接选它，所以最后一段是符号链接也收，一律按解开以后的算。
fn repo_dir(s: &str) -> Result<PathBuf, Error> {
    let p = check_path(s)?;
    let p = p.canonicalize().map_err(|_| e("not_found", format!("仓库不在：{s}")))?;
    if !p.is_dir() {
        return Err(e("bad_path", format!("仓库不是文件夹：{s}")));
    }
    let top = git(&p, &["rev-parse", "--show-toplevel"]).map_err(|x| match x.code {
        "git_failed" => e("not_repo", format!("不是 git 仓库：{s}")),
        _ => x,
    })?;
    let top = PathBuf::from(OsString::from_vec(trim_nl(&top).to_vec()));
    if top.canonicalize().ok().as_deref() != Some(&p) {
        return Err(e("not_repo", format!("要给工作区的根，不是里面的子文件夹：{s}")));
    }
    Ok(p)
}

fn trim_nl(b: &[u8]) -> &[u8] {
    b.strip_suffix(b"\n").unwrap_or(b)
}

/// 分支名、起点的字面检查：不以 `-` 开头（不会被当成选项），没有空白、控制字符。
fn check_ref(s: &str, what: &str) -> Result<(), Error> {
    if s.is_empty() || s.len() > REF_MAX {
        return Err(e("bad_args", format!("{what}要 1 到 {REF_MAX} 字节")));
    }
    if s.starts_with('-') || s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(e("bad_args", format!("{what}不合规则：{s}")));
    }
    Ok(())
}

/// 跑一次 `git -C <dir> <args…>`，返回标准输出。退出码不是 0 回 `git_failed`，带标准错误的第一行。
///
/// 环境里 `GIT_` 开头的变量全拿掉（不让外面的 `GIT_DIR` 之类把它引到别的仓库）；不问人要密码；
/// 关掉仓库配置里的 `core.fsmonitor`（它能指一个要跑的程序）。
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>, Error> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(["-c", "core.fsmonitor=false"]).args(args);
    for (k, _) in std::env::vars_os() {
        if k.as_bytes().starts_with(b"GIT_") {
            c.env_remove(k);
        }
    }
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    let out = crate::cmd::run(c, None, GIT_TIMEOUT, OUT_MAX).map_err(|x| match x {
        RunError::Spawn(x) => e("no_git", format!("git 起不来：{x}")),
        RunError::Timeout => e("timeout", format!("git 跑了 {} 秒没完，杀掉了", GIT_TIMEOUT.as_secs())),
        RunError::Wait(x) => e("git_failed", format!("等 git 出错：{x}")),
    })?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        let line: String = text.lines().next().unwrap_or("").chars().take(300).collect();
        return Err(e("git_failed", format!("git 没做成：{line}")));
    }
    if out.stdout.len() > OUT_MAX {
        return Err(e("too_large", "git 的输出超过 4 MiB"));
    }
    Ok(out.stdout)
}

/// `list` 里的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub wt_id: String,
    pub path: PathBuf,
    /// 短的分支名；游离的 HEAD、裸仓库没有
    pub branch: Option<String>,
    pub head: Option<String>,
    /// 主工作区（`git worktree list` 的第一项）
    pub main: bool,
    pub bare: bool,
    pub detached: bool,
    pub locked: bool,
    /// 目录没了，`git worktree prune` 会清掉它的登记
    pub prunable: bool,
}

impl Entry {
    pub fn json(&self) -> Value {
        json!({
            "wt_id": self.wt_id, "path": self.path.to_string_lossy(), "branch": self.branch, "head": self.head,
            "main": self.main, "bare": self.bare, "detached": self.detached, "locked": self.locked, "prunable": self.prunable,
        })
    }
}

/// 解 `git worktree list --porcelain -z` 的输出：每个属性以 NUL 结尾，每个工作区后面多一个 NUL。
pub fn parse_list(out: &[u8]) -> Vec<Entry> {
    let mut all = vec![];
    let mut cur: Option<Entry> = None;
    for field in out.split(|b| *b == 0) {
        if field.is_empty() {
            all.extend(cur.take());
            continue;
        }
        let (key, val) = match field.iter().position(|b| *b == b' ') {
            Some(i) => (&field[..i], &field[i + 1..]),
            None => (field, &field[..0]),
        };
        if key == b"worktree" {
            all.extend(cur.take());
            let path = PathBuf::from(OsStr::from_bytes(val));
            cur = Some(Entry {
                wt_id: wt_id(&path),
                path: normalize(&path),
                branch: None,
                head: None,
                main: all.is_empty(),
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(c) = cur.as_mut() else { continue };
        let text = String::from_utf8_lossy(val);
        match key {
            b"HEAD" => c.head = Some(text.into_owned()),
            b"branch" => c.branch = Some(text.strip_prefix("refs/heads/").unwrap_or(&text).to_string()),
            b"bare" => c.bare = true,
            b"detached" => c.detached = true,
            b"locked" => c.locked = true,
            b"prunable" => c.prunable = true,
            _ => {}
        }
    }
    all.extend(cur);
    all
}

fn entries(root: &Path) -> Result<Vec<Entry>, Error> {
    Ok(parse_list(&git(root, &["worktree", "list", "--porcelain", "-z"])?))
}

/// `list(repo_root)`：这个仓库登记的全部工作区，主工作区在第一个。
pub fn list(repo_root: &str) -> Result<Value, Error> {
    let root = repo_dir(repo_root)?;
    let all = entries(&root)?;
    let truncated = all.len() > LIST_MAX;
    let list: Vec<Value> = all.iter().take(LIST_MAX).map(Entry::json).collect();
    Ok(json!({"list": list, "truncated": truncated}))
}

/// `status` 的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub upstream: Option<String>,
    pub ahead: u64,
    pub behind: u64,
    /// 已暂存、没暂存、没跟踪、有冲突的文件各多少个
    pub staged: u64,
    pub unstaged: u64,
    pub untracked: u64,
    pub conflicted: u64,
}

impl Status {
    /// 有没有没提交的改动（没跟踪的文件也算：删工作区会把它们一起删掉）。
    pub fn dirty(&self) -> bool {
        self.staged + self.unstaged + self.untracked + self.conflicted > 0
    }
}

/// 解 `git status --porcelain=v2 --branch -z` 的输出。
pub fn parse_status(out: &[u8]) -> Status {
    let mut st = Status::default();
    let mut fields = out.split(|b| *b == 0);
    while let Some(f) = fields.next() {
        let text = String::from_utf8_lossy(f);
        if let Some(h) = text.strip_prefix("# branch.") {
            let (k, v) = h.split_once(' ').unwrap_or((h, ""));
            match k {
                "oid" => st.head = (v != "(initial)").then(|| v.to_string()),
                "head" => {
                    st.detached = v == "(detached)";
                    st.branch = (!st.detached).then(|| v.to_string());
                }
                "upstream" => st.upstream = Some(v.to_string()),
                "ab" => {
                    let mut it = v.split(' ');
                    st.ahead = it.next().and_then(|a| a.strip_prefix('+')).and_then(|a| a.parse().ok()).unwrap_or(0);
                    st.behind = it.next().and_then(|b| b.strip_prefix('-')).and_then(|b| b.parse().ok()).unwrap_or(0);
                }
                _ => {}
            }
            continue;
        }
        let b = text.as_bytes();
        match b.first() {
            Some(b'1' | b'2') => {
                st.staged += u64::from(b.get(2).is_some_and(|x| *x != b'.'));
                st.unstaged += u64::from(b.get(3).is_some_and(|y| *y != b'.'));
                // 改名、复制：后面多一段原来的路径，不是新的一项
                if b[0] == b'2' {
                    fields.next();
                }
            }
            Some(b'u') => st.conflicted += 1,
            Some(b'?') => st.untracked += 1,
            _ => {}
        }
    }
    st
}

fn status_of(wt: &Path) -> Result<Status, Error> {
    Ok(parse_status(&git(
        wt,
        &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"],
    )?))
}

fn status_json(wt: &Path, st: &Status) -> Value {
    json!({
        "wt_id": wt_id(wt), "path": wt.to_string_lossy(), "branch": st.branch, "head": st.head, "detached": st.detached,
        "upstream": st.upstream, "ahead": st.ahead, "behind": st.behind,
        "staged": st.staged, "unstaged": st.unstaged, "untracked": st.untracked, "conflicted": st.conflicted, "dirty": st.dirty(),
    })
}

/// `status(worktree_path)`：只读。分支、领先落后几个提交、有没有没提交的改动。
pub fn status(worktree_path: &str) -> Result<Value, Error> {
    let wt = real_dir(worktree_path, "工作区")?;
    let wt = repo_dir(&wt.to_string_lossy())?;
    Ok(status_json(&wt, &status_of(&wt)?))
}

/// `create(repo_root, branch, base, path)`：在 `path` 建一个新工作区。
///
/// - `branch` 还没有：从 `base`（不写是 `HEAD`）开一个新分支；
/// - `branch` 已经有：不能再写 `base`（回 `branch_exists`），把它签出到新工作区；
/// - `path` 必须还不存在，上一级必须在；落点按「上一级解开符号链接以后接最后一段」算，不能在仓库的 `.git` 里面。
pub fn create(repo_root: &str, branch: &str, base: Option<&str>, path: &str) -> Result<Value, Error> {
    let root = repo_dir(repo_root)?;
    check_ref(branch, "branch")?;
    if let Some(b) = base {
        check_ref(b, "base")?;
    }
    git(&root, &["check-ref-format", "--branch", branch]).map_err(|_| e("bad_args", format!("分支名不合 git 的规则：{branch}")))?;
    let p = check_path(path)?;
    if std::fs::symlink_metadata(&p).is_ok() {
        return Err(e("exists", format!("已经有这个路径了：{path}")));
    }
    let (Some(parent), Some(leaf)) = (p.parent(), p.file_name()) else {
        return Err(e("bad_path", "路径要有上一级和名字"));
    };
    let parent = parent.canonicalize().map_err(|_| e("not_found", "上一级文件夹不在"))?;
    if !parent.is_dir() {
        return Err(e("bad_path", "上一级不是文件夹"));
    }
    let target = parent.join(leaf);
    if target.as_os_str().len() > PATH_MAX {
        return Err(e("bad_path", format!("解开符号链接以后超过 {PATH_MAX} 字节")));
    }
    let common = git(&root, &["rev-parse", "--git-common-dir"])?;
    let common = root.join(OsStr::from_bytes(trim_nl(&common)));
    if let Ok(c) = common.canonicalize()
        && target.starts_with(&c)
    {
        return Err(e("bad_path", "不能建在仓库的 .git 里面"));
    }
    let exists = git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok();
    let target_os = target.as_os_str();
    if exists {
        if base.is_some() {
            return Err(e("branch_exists", format!("分支 {branch} 已经有了，不能再给 base")));
        }
        git(
            &root,
            &[OsStr::new("worktree"), OsStr::new("add"), OsStr::new("--"), target_os, OsStr::new(branch)],
        )?;
    } else {
        let base = base.unwrap_or("HEAD");
        git(&root, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{base}^{{commit}}")])
            .map_err(|_| e("bad_args", format!("base 不是一个提交：{base}")))?;
        git(
            &root,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new(branch),
                OsStr::new("--"),
                target_os,
                OsStr::new(base),
            ],
        )?;
    }
    let target = normalize(&target);
    Ok(status_json(&target, &status_of(&target)?))
}

/// `remove(repo_root, path, force)`：删掉一个工作区（目录和登记；分支留着）。
///
/// - `path` 解开符号链接以后必须正好是 `repo_root` 登记的工作区之一，最后一段不能是符号链接；
/// - 主工作区不删（`main_worktree`）；锁着的不删（`locked`）；
/// - 有没提交的改动（含没跟踪的文件）时，`force` 不是真就不删，回 `dirty`。`force` 只该在人点了确认以后给。
pub fn remove(repo_root: &str, path: &str, force: bool) -> Result<Value, Error> {
    let root = repo_dir(repo_root)?;
    let wt = real_dir(path, "工作区")?;
    let all = entries(&root)?;
    let Some(hit) = all.iter().find(|x| x.path == wt) else {
        return Err(e("not_found", format!("不是这个仓库登记的工作区：{path}")));
    };
    if hit.main {
        return Err(e("main_worktree", "主工作区不能删"));
    }
    if hit.locked {
        return Err(e("locked", "这个工作区锁着（git worktree lock），先解锁"));
    }
    if !force {
        let st = status_of(&wt)?;
        if st.dirty() {
            return Err(e(
                "dirty",
                format!(
                    "有没提交的改动：已暂存 {}、没暂存 {}、没跟踪 {}、冲突 {}。确认要删再带 force",
                    st.staged, st.unstaged, st.untracked, st.conflicted
                ),
            ));
        }
    }
    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.extend([OsStr::new("--"), wt.as_os_str()]);
    git(&root, &args)?;
    Ok(json!({"wt_id": hit.wt_id, "path": wt.to_string_lossy(), "removed": true}))
}

/// 按方法名分发。`args` 里该是字符串的不是字符串、缺了的，回 `bad_args`。
pub fn call(method: &str, args: &Value) -> Result<Value, Error> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).ok_or_else(|| e("bad_args", format!("缺 {k}，要是字符串")));
    let opt = |k: &str| match args.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(x)) => Ok(Some(x.as_str())),
        Some(_) => Err(e("bad_args", format!("{k} 要是字符串"))),
    };
    match method {
        "list" => list(s("repo_root")?),
        "create" => create(s("repo_root")?, s("branch")?, opt("base")?, s("path")?),
        "status" => status(s("worktree_path")?),
        "remove" => {
            let force = match args.get("force") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(e("bad_args", "force 要是布尔值")),
            };
            remove(s("repo_root")?, s("path")?, force)
        }
        _ => Err(e("unknown_method", format!("没有方法 {method}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个有一次提交的临时仓库。本机没有 `git` 时返回 `None`，那一项检查跳过。
    fn repo(name: &str) -> Option<PathBuf> {
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("没有 git，跳过");
            return None;
        }
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fy-wt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "a.txt"]).unwrap();
        git(
            &root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "first",
            ],
        )
        .unwrap();
        Some(base)
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn wt_id_is_stable_and_follows_symlinks() {
        // 算法写死：这个值变了，存下来的工作区号就全对不上了
        assert_eq!(wt_id(Path::new("/nonexistent-finyard/a")), "wt-be0b1170fd639ec1");
        assert!(finyard_plugin::agent::wt_id_ok(&wt_id(Path::new("/"))));
        let base = std::env::temp_dir().join(format!("fy-wtid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        assert_eq!(wt_id(&base.join("link")), wt_id(&base.join("real")));
        // 还不存在的：上一级解开再接最后一段
        assert_eq!(wt_id(&base.join("link/new")), wt_id(&base.join("real/new")));
        assert_ne!(wt_id(&base.join("real")), wt_id(&base.join("real/new")));
        // 末尾多写的 `/`、`/.` 不改号：在的、不在的、连上一级都不在的
        for p in [s(&base.join("link")), s(&base.join("link/new")), "/nonexistent-finyard/a".into()] {
            for tail in ["/", "//", "/."] {
                assert_eq!(wt_id(Path::new(&(p.clone() + tail))), wt_id(Path::new(&p)), "{p}{tail}");
            }
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn path_literal_checks() {
        // 末尾的 `/`、多写的 `/` 和 `.` 都去掉，根还是根
        for (given, want) in [
            ("/a/b", "/a/b"),
            ("/a/b/", "/a/b"),
            ("/a//b/.", "/a/b"),
            ("/./a/./b//", "/a/b"),
            ("/", "/"),
            ("//.", "/"),
        ] {
            assert_eq!(check_path(given).unwrap().as_os_str(), want, "{given}");
        }
        for bad in ["", "a/b", "/a/../b", "/a/\nb", "/a/\u{7f}b", "/a/\u{1b}[0m"] {
            assert_eq!(check_path(bad).unwrap_err().code, "bad_path", "{bad:?}");
        }
        assert_eq!(check_path(&format!("/{}", "a".repeat(PATH_MAX))).unwrap_err().code, "bad_path");
        for bad in ["", "-b", "a b", "a\tb", "a\nb"] {
            assert_eq!(check_ref(bad, "branch").unwrap_err().code, "bad_args", "{bad:?}");
        }
    }

    #[test]
    fn parses_porcelain() {
        let out = b"worktree /r\0HEAD 1111\0branch refs/heads/main\0\0worktree /r-b\0HEAD 2222\0detached\0locked why\0\0worktree /gone\0HEAD 3333\0branch refs/heads/x/y\0prunable gitdir file points to non-existent location\0\0";
        let l = parse_list(out);
        assert_eq!(l.len(), 3);
        assert!(l[0].main && !l[1].main && l[0].branch.as_deref() == Some("main"));
        assert!(l[1].detached && l[1].locked && l[1].branch.is_none());
        assert!(l[2].prunable && l[2].branch.as_deref() == Some("x/y"));
        let st = parse_status(
            b"# branch.oid abcd\0# branch.head task/a\0# branch.upstream origin/task/a\0# branch.ab +2 -3\x001 M. N... 100644 100644 100644 a b f1\x001 .M N... 100644 100644 100644 a b f2\x002 R. N... 100644 100644 100644 a b R100 new\0old\0u UU N... 1 2 3 4 a b c f3\0? f4\0",
        );
        assert_eq!(
            (st.branch.as_deref(), st.upstream.as_deref(), st.ahead, st.behind),
            (Some("task/a"), Some("origin/task/a"), 2, 3)
        );
        assert_eq!((st.staged, st.unstaged, st.conflicted, st.untracked), (2, 1, 1, 1));
        assert!(st.dirty());
        let clean = parse_status(b"# branch.oid (initial)\0# branch.head (detached)\0");
        assert!(!clean.dirty() && clean.detached && clean.head.is_none() && clean.branch.is_none());
    }

    /// 建、列、看、删走一遍；有改动不带 `force` 不删。
    #[test]
    fn create_list_status_remove() {
        let Some(base) = repo("flow") else { return };
        let root = s(&base.join("repo"));
        let wt = s(&base.join("wt-a"));
        let made = create(&root, "task/a", None, &wt).unwrap();
        assert_eq!(
            (made["branch"].as_str(), made["dirty"].as_bool(), made["path"].as_str()),
            (Some("task/a"), Some(false), Some(wt.as_str()))
        );
        assert_eq!(made["wt_id"], wt_id(Path::new(&wt)));
        let l = list(&root).unwrap();
        let l = l["list"].as_array().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(
            (l[0]["main"].as_bool(), l[1]["branch"].as_str(), &l[1]["wt_id"]),
            (Some(true), Some("task/a"), &made["wt_id"])
        );
        // 在工作区里问 list 也行，主工作区还是第一个
        assert_eq!(list(&wt).unwrap()["list"][0]["path"], root.as_str());
        // 同一个路径、同一个分支再建：不行
        assert_eq!(create(&root, "task/b", None, &wt).unwrap_err().code, "exists");
        assert_eq!(create(&root, "task/a", Some("main"), &s(&base.join("wt-x"))).unwrap_err().code, "branch_exists");
        assert_eq!(
            create(&root, "task/c", Some("no-such-rev"), &s(&base.join("wt-x"))).unwrap_err().code,
            "bad_args"
        );
        assert_eq!(create(&root, "a..b", None, &s(&base.join("wt-x"))).unwrap_err().code, "bad_args");
        assert_eq!(create(&root, "task/d", None, &format!("{root}/.git/wt-in")).unwrap_err().code, "bad_path");
        assert!(!base.join("wt-x").exists());
        // 有没跟踪的文件：算有改动，不带 force 不删
        std::fs::write(base.join("wt-a/new.txt"), "x").unwrap();
        let st = status(&wt).unwrap();
        assert_eq!(
            (st["untracked"].as_u64(), st["dirty"].as_bool(), st["ahead"].as_u64()),
            (Some(1), Some(true), Some(0))
        );
        assert_eq!(remove(&root, &wt, false).unwrap_err().code, "dirty");
        assert!(base.join("wt-a/new.txt").exists());
        assert_eq!(remove(&root, &root, true).unwrap_err().code, "main_worktree");
        let gone = remove(&root, &wt, true).unwrap();
        assert_eq!((gone["removed"].as_bool(), &gone["wt_id"]), (Some(true), &made["wt_id"]));
        assert!(!base.join("wt-a").exists());
        assert_eq!(list(&root).unwrap()["list"].as_array().unwrap().len(), 1);
        // 分支留着：不带 base 再建就是签出它
        let again = create(&root, "task/a", None, &wt).unwrap();
        assert_eq!(again["branch"], "task/a");
        assert_eq!(remove(&root, &wt, false).unwrap()["removed"], true);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// 符号链接指到别处、不是登记的工作区、不是仓库：都拒，什么都不删。
    #[test]
    fn refuses_symlink_escape_and_strangers() {
        let Some(base) = repo("esc") else { return };
        let root = s(&base.join("repo"));
        let wt = s(&base.join("wt-a"));
        create(&root, "task/a", None, &wt).unwrap();
        // 最后一段是符号链接，指着一个真的工作区：不收。末尾多写 `/`、`/.` 会让系统跟过去、看着像个文件夹，一样不收
        std::os::unix::fs::symlink(base.join("wt-a"), base.join("link")).unwrap();
        for tail in ["", "/", "//", "/.", "/./", "/.//."] {
            let link = s(&base.join("link")) + tail;
            assert_eq!(remove(&root, &link, false).unwrap_err().code, "bad_path", "{link}");
            assert_eq!(remove(&root, &link, true).unwrap_err().code, "bad_path", "{link}");
            assert_eq!(status(&link).unwrap_err().code, "bad_path", "{link}");
            // 不是符号链接的，末尾多写的不碍事
            assert_eq!(status(&(wt.clone() + tail)).unwrap()["path"], wt.as_str(), "{tail}");
            assert_eq!(list(&(root.clone() + tail)).unwrap()["list"][0]["path"], root.as_str(), "{tail}");
        }
        // 一个不相干的文件夹：不是登记的工作区
        std::fs::create_dir_all(base.join("other")).unwrap();
        std::fs::write(base.join("other/keep.txt"), "x").unwrap();
        assert_eq!(remove(&root, &s(&base.join("other")), true).unwrap_err().code, "not_found");
        assert_eq!(status(&s(&base.join("other"))).unwrap_err().code, "not_repo");
        assert_eq!(list(&s(&base.join("other"))).unwrap_err().code, "not_repo");
        // 工作区里面的子文件夹：不是工作区的根
        std::fs::create_dir_all(base.join("wt-a/sub")).unwrap();
        assert_eq!(remove(&root, &s(&base.join("wt-a/sub")), true).unwrap_err().code, "not_found");
        assert_eq!(status(&s(&base.join("wt-a/sub"))).unwrap_err().code, "not_repo");
        // 中间一段是符号链接、指到工作区的上一级：解开以后是登记的那个，照常办
        std::os::unix::fs::symlink(&base, base.join("up")).unwrap();
        assert_eq!(status(&s(&base.join("up/wt-a"))).unwrap()["wt_id"], wt_id(Path::new(&wt)));
        // 落点已经有东西（哪怕是断头的符号链接）：不建
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("dangling")).unwrap();
        for tail in ["", "/", "/."] {
            let to = s(&base.join("dangling")) + tail;
            assert_eq!(create(&root, "task/b", None, &to).unwrap_err().code, "exists", "{to}");
        }
        assert!(!base.join("nowhere").exists());
        assert_eq!(create(&root, "task/b", None, &s(&base.join("no-parent/wt"))).unwrap_err().code, "not_found");
        assert_eq!(remove(&root, &s(&base.join("nowhere")), true).unwrap_err().code, "not_found");
        assert!(base.join("other/keep.txt").exists() && base.join("wt-a/a.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn call_checks_args() {
        for (m, a) in [
            ("list", json!({})),
            ("list", json!({"repo_root": 1})),
            ("create", json!({"repo_root": "/x", "branch": "b"})),
            ("create", json!({"repo_root": "/x", "branch": "b", "path": "/y", "base": 1})),
            ("status", json!({"path": "/x"})),
            ("remove", json!({"repo_root": "/x", "path": "/y", "force": "yes"})),
        ] {
            assert_eq!(call(m, &a).unwrap_err().code, "bad_args", "{m} {a}");
        }
        assert_eq!(call("prune", &json!({})).unwrap_err().code, "unknown_method");
        assert_eq!(call("list", &json!({"repo_root": "relative"})).unwrap_err().code, "bad_path");
    }
}
