//! 清单 `plugin.toml`（B1、B2）。[`read`] 读全；[`ui_part`] 只读界面那一部分，界面用。

use std::path::{Path, PathBuf};

/// 清单最大 64 KiB。
pub const MAX_BYTES: u64 = 64 * 1024;

/// 读 `plugin.toml` 的字节。没有清单返回 `Ok(None)`。
/// 只读普通文件（解开软链接以后），超过 [`MAX_BYTES`] 算错，读的时候也按上限截断（见 [`crate::home::read_capped`]）。
pub fn read_bytes(dir: &Path) -> Result<Option<Vec<u8>>, String> {
    crate::home::read_capped(&dir.join("plugin.toml"), MAX_BYTES)
}

/// [`read_bytes`] 再按 UTF-8 解开。
pub fn read_text(dir: &Path) -> Result<Option<String>, String> {
    match read_bytes(dir)? {
        None => Ok(None),
        Some(b) => String::from_utf8(b).map(Some).map_err(|_| "plugin.toml 不是 UTF-8".to_string()),
    }
}

/// 界面怎么来（`[ui] mode`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ui {
    /// 插件自带的 `.slint` 文件，相对插件文件夹。只收内置插件的（[`crate::plugins::USER_SLINT`]）。
    Slint(String),
    /// 声明式：插件发 JSON 树，主程序画（`docs/decl-ui.md`）。用户放进来的也能用。
    Decl,
}

/// 读 `[ui]` 一节。两种只能选一种：写了 `mode = "declarative"` 又写 `file` 算错。
fn ui_mode(ui: &toml::Table) -> Result<Ui, String> {
    let file = match ui.get("file") {
        None => None,
        Some(v) => Some(v.as_str().ok_or("[ui] file 要是字符串")?),
    };
    match ui.get("mode").map(|v| v.as_str()) {
        None | Some(Some("slint")) => Ok(Ui::Slint(file.ok_or("缺 [ui] file")?.to_string())),
        Some(Some("declarative")) if file.is_some() => Err("[ui] mode = \"declarative\" 不用界面文件，把 file 那一行删掉".into()),
        Some(Some("declarative")) => Ok(Ui::Decl),
        Some(_) => Err("[ui] mode 只能是 \"declarative\" 或 \"slint\"".into()),
    }
}

pub struct UiPart {
    pub id: String,
    pub ui: Ui,
    pub min_width: f32,
    pub min_height: f32,
}

/// 读 `plugin.toml` 的 `id` 和 `[ui]`。没有清单时返回 `Ok(None)`；有清单却没有 `[ui]` 算错。
pub fn ui_part(dir: &Path) -> Result<Option<UiPart>, String> {
    let Some(text) = read_text(dir)? else { return Ok(None) };
    let m: toml::Table = text.parse().map_err(|e| format!("plugin.toml：{e}"))?;
    let id = m.get("id").and_then(|v| v.as_str()).ok_or("缺 id")?;
    if !crate::theme::valid_id(id) {
        return Err(format!("id 不合规则：{id}"));
    }
    let ui = m.get("ui").and_then(|v| v.as_table()).ok_or("没有 [ui]，这个插件没有界面")?;
    let mode = ui_mode(ui)?;
    let size = |k: &str| match ui.get(k) {
        None => Ok(0.0),
        Some(v) => v
            .as_integer()
            .map(|n| n as f64)
            .or_else(|| v.as_float())
            .filter(|n| *n >= 0.0)
            .map(|n| n as f32)
            .ok_or_else(|| format!("[ui] {k} 要是不小于 0 的数")),
    };
    Ok(Some(UiPart {
        id: id.to_string(),
        ui: mode,
        min_width: size("min_width")?,
        min_height: size("min_height")?,
    }))
}

/// 读全的清单。
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub protocol: Option<u32>,
    pub description: String,
    pub author: String,
    /// `[process]`：可执行文件（解开软链接后的绝对路径，已核对在插件文件夹里）和参数。
    pub process: Option<(PathBuf, Vec<String>)>,
    /// `[process] detached = "keep"`：它起的、自己脱离出去的后台进程，退出后留下。默认 `reap`：收。
    pub keep: bool,
    pub ui: Option<Ui>,
    pub theme: Option<String>,
    pub uses: Vec<String>,
    /// 给别的插件提供的能力（P1）。
    pub provides: Vec<String>,
}

impl Manifest {
    /// 只有数据（B2）：没有进程。
    pub fn data_only(&self) -> bool {
        self.process.is_none()
    }
}

/// 读 `plugin.toml`。没有清单返回 `Ok(None)`：这个文件夹不算插件（A4「清单后到」）。
/// 别的问题都返回 `Err`，写明是哪一项（B1「清单有错」）。
pub fn read(dir: &Path) -> Result<Option<Manifest>, String> {
    let Some(text) = read_text(dir)? else { return Ok(None) };
    let m: toml::Table = text.parse().map_err(|e: toml::de::Error| format!("plugin.toml 读不出来：{}", e.message()))?;
    let s = |k: &str, need: bool| -> Result<String, String> {
        match m.get(k) {
            None if need => Err(format!("缺 {k}")),
            None => Ok(String::new()),
            Some(v) => v.as_str().map(str::to_string).ok_or_else(|| format!("{k} 要是字符串")),
        }
    };
    let id = s("id", true)?;
    if !crate::theme::valid_id(&id) {
        return Err(format!("id 不合规则：{id}"));
    }
    let strs = |v: Option<&toml::Value>, k: &str| -> Result<Vec<String>, String> {
        match v {
            None => Ok(vec![]),
            Some(v) => v
                .as_array()
                .and_then(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect::<Option<Vec<_>>>())
                .ok_or_else(|| format!("{k} 要是字符串的数组")),
        }
    };
    let table = |k: &str| -> Result<Option<&toml::Table>, String> {
        match m.get(k) {
            None => Ok(None),
            Some(v) => v.as_table().map(Some).ok_or_else(|| format!("[{k}] 要是一节")),
        }
    };
    let base = dir.canonicalize().map_err(|e| format!("插件文件夹：{e}"))?;
    // 文件路径解开软链接后必须还在插件文件夹里（D1）
    let inside = |k: &str, rel: &str| -> Result<PathBuf, String> {
        let p = base.join(rel).canonicalize().map_err(|e| format!("{k} {rel}：{e}"))?;
        if !p.starts_with(&base) {
            return Err(format!("{k} 不在插件文件夹里：{rel}"));
        }
        Ok(p)
    };
    let mut keep = false;
    let process = match table("process")? {
        None => None,
        Some(t) => {
            let exec = t.get("exec").and_then(|v| v.as_str()).ok_or("缺 [process] exec")?;
            let exe = inside("[process] exec", exec)?;
            keep = match t.get("detached") {
                None => false,
                Some(v) => match v.as_str() {
                    Some("reap") => false,
                    Some("keep") => true,
                    _ => return Err("[process] detached 只能是 \"reap\" 或 \"keep\"".into()),
                },
            };
            Some((exe, strs(t.get("args"), "[process] args")?))
        }
    };
    let protocol = match m.get("protocol") {
        None if process.is_some() => return Err("有 [process] 就要写 protocol".into()),
        None => None,
        Some(v) => match v.as_integer() {
            Some(1) => Some(1),
            _ => return Err(format!("protocol 只能是 1，写的是 {v}")),
        },
    };
    let ui = match table("ui")? {
        None => None,
        Some(t) => {
            let mode = ui_mode(t)?;
            if let Ui::Slint(f) = &mode {
                inside("[ui] file", f)?;
            }
            Some(mode)
        }
    };
    if ui.is_some() && process.is_none() {
        return Err("有 [ui] 就必须有 [process]".into());
    }
    let theme = match table("theme")? {
        None => None,
        Some(t) => {
            let f = t.get("file").and_then(|v| v.as_str()).ok_or("缺 [theme] file")?;
            inside("[theme] file", f)?;
            Some(f.to_string())
        }
    };
    if process.is_none() && theme.is_none() {
        return Err("既没有 [process] 也没有 [theme]".into());
    }
    let uses = strs(m.get("uses"), "uses")?;
    let provides = strs(m.get("provides"), "provides")?;
    // P1：能力名照 id 的规则；host. 开头的归核心；依赖只有一层
    if let Some(bad) = uses.iter().chain(&provides).find(|c| !crate::theme::valid_id(c)) {
        return Err(format!("能力名不合规则：{bad}"));
    }
    if let Some(h) = provides.iter().find(|c| c.starts_with("host.")) {
        return Err(format!("provides 里不能有 host. 开头的：{h}"));
    }
    if !provides.is_empty() && uses.iter().any(|u| !u.starts_with("host.")) {
        return Err("提供能力的插件不能再用别的插件（依赖只有一层）".into());
    }
    // 人通道（回答待处理）不给提供方：跑外部代理的插件在结构上就够不着它，代理没法借它自己批准自己
    if !provides.is_empty() && uses.iter().any(|u| u == crate::coord::CAP_NEEDS) {
        return Err("提供能力的插件不能用 host.needs（回答待处理只给界面插件）".into());
    }
    Ok(Some(Manifest {
        name: s("name", true)?,
        version: s("version", true)?,
        description: s("description", false)?,
        author: s("author", false)?,
        uses,
        provides,
        id,
        protocol,
        process,
        keep,
        ui,
        theme,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ui_part() {
        let dir = std::env::temp_dir().join(format!("fy-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(ui_part(&dir).unwrap().is_none());
        let write = |s: &str| std::fs::write(dir.join("plugin.toml"), s).unwrap();
        write("id = \"t.ui\"\nname = \"n\"\nversion = \"1\"\n[ui]\nfile = \"ui/main.slint\"\nmin_width = 300\nmin_height = 120.5\n");
        let u = ui_part(&dir).unwrap().unwrap();
        assert_eq!(
            (u.id.as_str(), u.ui, u.min_width, u.min_height),
            ("t.ui", Ui::Slint("ui/main.slint".into()), 300.0, 120.5)
        );
        write("id = \"t.ui\"\n[ui]\nmode = \"declarative\"\nmin_width = 300\n");
        let u = ui_part(&dir).unwrap().unwrap();
        assert_eq!((u.ui, u.min_width), (Ui::Decl, 300.0));
        write("id = \"t.ui\"\n[ui]\nmode = \"declarative\"\nfile = \"a\"\n");
        assert!(ui_part(&dir).is_err());
        write("id = \"t.ui\"\n");
        assert!(ui_part(&dir).is_err());
        write("id = \"T\"\n[ui]\nfile = \"a\"\n");
        assert!(ui_part(&dir).is_err());
        write("id = \"t\"\n[ui]\nfile = \"a\"\nmin_width = -1\n");
        assert!(ui_part(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 管道、指向 /dev/zero 的软链接、很大的普通文件都马上算错，不卡、不吃内存。
    #[test]
    fn refuses_pipe_device_and_big_file() {
        let dir = std::env::temp_dir().join(format!("fy-manifest-odd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("plugin.toml");
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: c 是以 0 结尾的路径
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let try_read = |d: PathBuf| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send((read(&d).err(), ui_part(&d).err()));
            });
            rx.recv_timeout(std::time::Duration::from_secs(3)).expect("3 秒没读完：卡住了")
        };
        let (a, b) = try_read(dir.clone());
        assert!(a.unwrap().contains("不是普通文件") && b.unwrap().contains("不是普通文件"));
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &p).unwrap();
        let (a, b) = try_read(dir.clone());
        assert!(a.unwrap().contains("不是普通文件") && b.unwrap().contains("不是普通文件"));
        std::fs::remove_file(&p).unwrap();
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(MAX_BYTES + 1).unwrap();
        let (a, b) = try_read(dir.clone());
        assert!(a.unwrap().contains("超过 64 KiB") && b.unwrap().contains("超过 64 KiB"));
        // 正好 64 KiB 的不算超：只看后面的 TOML 错
        f.set_len(MAX_BYTES).unwrap();
        assert!(!read(&dir).unwrap_err().contains("超过"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_full_manifest_and_names_the_problem() {
        let dir = std::env::temp_dir().join(format!("fy-manifest-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/x"), "").unwrap();
        std::fs::write(dir.join("t.toml"), "").unwrap();
        assert_eq!(read(&dir), Ok(None));
        let w = |s: &str| std::fs::write(dir.join("plugin.toml"), s).unwrap();
        let ok = "id = \"a.b\"\nname = \"n\"\nversion = \"1\"\nprotocol = 1\nuses = [\"host.plugins\"]\n[process]\nexec = \"bin/x\"\nargs = [\"k\"]\n";
        w(ok);
        let m = read(&dir).unwrap().unwrap();
        assert_eq!((m.id.as_str(), m.uses.len(), m.process.as_ref().unwrap().1.len()), ("a.b", 1, 1));
        w("id = \"t\"\nname = \"n\"\nversion = \"1\"\n[theme]\nfile = \"t.toml\"\n");
        assert!(read(&dir).unwrap().unwrap().data_only());
        let bad = [
            ("id = [", "读不出来"),
            ("id = \"t\"\nversion = \"1\"\n[theme]\nfile = \"t.toml\"\n", "缺 name"),
            ("id = \"..\"\nname = \"n\"\nversion = \"1\"\n", "id 不合规则"),
            (
                "id = \"t\"\nname = \"n\"\nversion = \"1\"\n[ui]\nfile = \"t.toml\"\n",
                "[ui] 就必须有 [process]",
            ),
            (
                "id = \"t\"\nname = \"n\"\nversion = \"1\"\nprotocol = 1\n[process]\nexec = \"../x\"\n",
                "[process] exec",
            ),
            ("id = \"t\"\nname = \"n\"\nversion = \"1\"\n[process]\nexec = \"bin/x\"\n", "protocol"),
            ("id = \"t\"\nname = \"n\"\nversion = \"1\"\n", "既没有"),
            (&ok.replace("uses = [\"host.plugins\"]", "provides = [\"host.x\"]"), "host. 开头"),
            (
                &ok.replace("uses = [\"host.plugins\"]", "provides = [\"agent\"]\nuses = [\"x\"]"),
                "依赖只有一层",
            ),
            (
                &ok.replace("uses = [\"host.plugins\"]", "provides = [\"agent\"]\nuses = [\"host.coord\", \"host.needs\"]"),
                "不能用 host.needs",
            ),
            (&ok.replace("uses = [\"host.plugins\"]", "uses = [\"Agent\"]"), "能力名不合规则"),
            (&ok.replace("uses = [\"host.plugins\"]", "provides = [\"a_b\"]"), "能力名不合规则"),
        ];
        // 声明式界面：不用界面文件；两种都写、不认识的写法说得出错在哪
        for (ui, want) in [
            ("mode = \"declarative\"\nmin_width = 300", Ok(Ui::Decl)),
            ("file = \"t.toml\"", Ok(Ui::Slint("t.toml".into()))),
            ("mode = \"slint\"\nfile = \"t.toml\"", Ok(Ui::Slint("t.toml".into()))),
            ("mode = \"declarative\"\nfile = \"t.toml\"", Err("把 file 那一行删掉")),
            ("mode = \"declarative\"\nfile = 5", Err("file 要是字符串")),
            ("mode = \"slint\"", Err("缺 [ui] file")),
            ("mode = \"html\"", Err("mode 只能是")),
            ("mode = 1", Err("mode 只能是")),
            ("file = \"../x\"", Err("[ui] file")),
        ] {
            w(&format!("{ok}[ui]\n{ui}\n"));
            match (read(&dir), want) {
                (Ok(Some(m)), Ok(u)) => assert_eq!(m.ui, Some(u)),
                (Err(e), Err(why)) => assert!(e.contains(why), "{ui}：{e}"),
                (got, want) => panic!("{ui}：要 {want:?}，得到 {got:?}"),
            }
        }
        // 提供方能用 host. 开头的
        w(&ok.replace("uses = [\"host.plugins\"]", "provides = [\"agent\"]\nuses = [\"host.plugins\"]"));
        assert_eq!(read(&dir).unwrap().unwrap().provides, ["agent"]);
        // 提供方能用协调的插件通道和工作区；界面插件（不提供能力）能用人通道
        w(&ok.replace(
            "uses = [\"host.plugins\"]",
            "provides = [\"agent\"]\nuses = [\"host.coord\", \"host.worktree\"]",
        ));
        assert_eq!(read(&dir).unwrap().unwrap().uses, ["host.coord", "host.worktree"]);
        w(&ok.replace("uses = [\"host.plugins\"]", "uses = [\"host.needs\", \"host.coord\", \"agent\"]"));
        assert_eq!(read(&dir).unwrap().unwrap().uses.len(), 3);
        for (text, why) in bad {
            w(text);
            let e = read(&dir).unwrap_err();
            assert!(e.contains(why), "{text:?}：{e}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
