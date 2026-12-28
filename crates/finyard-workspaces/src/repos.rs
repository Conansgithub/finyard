//! 登记了哪些仓库（`<数据目录>/repos.json`），和新工作区放在哪。
use finyard_core::home::{self, SetAside};
use finyard_plugin::serde_json::{self, Value, json};
use std::path::Path;

const FILE: &str = "repos.json";
/// 最多登记这么多个。每个都要定时问核心，再多就问不过来了。
pub const MAX: usize = 50;

/// 登记过的仓库（主工作区的路径，照登记的先后）。文件坏了的改名留着，返回给人看的一句话。
pub fn load(dir: &Path) -> Result<Vec<String>, String> {
    let parse = |b: &[u8]| -> Result<Vec<String>, String> {
        let v: Value = serde_json::from_slice(b).map_err(|e| e.to_string())?;
        if v["v"] != 1 {
            return Err(format!("不认识的版本 {}", v["v"]));
        }
        let all = v["repos"].as_array().ok_or("没有 repos")?;
        let mut out: Vec<String> = vec![];
        for r in all.iter().filter_map(Value::as_str) {
            if Path::new(r).is_absolute() && !out.iter().any(|x| x == r) && out.len() < MAX {
                out.push(r.into());
            }
        }
        Ok(out)
    };
    match home::load_or_set_aside(&dir.join(FILE), parse) {
        Ok(v) => Ok(v.unwrap_or_default()),
        Err(SetAside::Moved(to)) => Err(format!(
            "登记的仓库读不出来，原文件改名为 {}，要重新登记",
            to.file_name().unwrap_or_default().to_string_lossy()
        )),
        Err(SetAside::Stuck(why)) => Err(format!("登记的仓库读不出来：{why}")),
    }
}

pub fn save(dir: &Path, roots: &[&str]) -> std::io::Result<()> {
    home::write_atomic(&dir.join(FILE), json!({"v": 1, "repos": roots}).to_string().as_bytes())
}

/// 仓库的短名：文件夹名，裸仓库去掉 `.git`。
pub fn short(root: &str) -> String {
    let leaf = Path::new(root)
        .file_name()
        .map_or_else(|| root.to_string(), |n| n.to_string_lossy().into_owned());
    match leaf.strip_suffix(".git") {
        Some(x) if !x.is_empty() => x.into(),
        _ => leaf,
    }
}

/// 新工作区放在哪：主工作区旁边的 `<仓库>-<分支>`。分支名里不适合当文件夹名的字都换成 `-`；
/// 已经有的（`taken`：磁盘上有、正在建）后面加 `-2`、`-3`。`branch` 换完什么都不剩、仓库没有上一级时是 `None`。
pub fn plan(root: &str, branch: &str, taken: impl Fn(&str) -> bool) -> Option<String> {
    let mut slug = String::new();
    for c in branch.trim().chars() {
        let c = if c.is_alphanumeric() || matches!(c, '_' | '.') { c } else { '-' };
        if c != '-' || !slug.ends_with('-') {
            slug.push(c);
        }
    }
    // 一段文件名最多 255 字节，留出仓库名和后面的数
    while slug.len() > 100 {
        slug.pop();
    }
    let slug = slug.trim_matches(['-', '.']);
    if slug.is_empty() {
        return None;
    }
    let base = Path::new(root).parent()?.join(format!("{}-{slug}", short(root))).to_string_lossy().into_owned();
    std::iter::once(base.clone()).chain((2..100).map(|i| format!("{base}-{i}"))).find(|p| !taken(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_a_sibling_folder() {
        let free = |_: &str| false;
        assert_eq!(plan("/w/shop", "task/login", free).as_deref(), Some("/w/shop-task-login"));
        assert_eq!(plan("/w/shop.git", " fix ", free).as_deref(), Some("/w/shop-fix"));
        assert_eq!(plan("/w/shop", "订单/导出 #2", free).as_deref(), Some("/w/shop-订单-导出-2"));
        // 拼不出跑到别处去的路径
        assert_eq!(plan("/w/shop", "../../etc", free).as_deref(), Some("/w/shop-etc"));
        assert_eq!(plan("/w/shop", "/..//", free), None);
        assert_eq!(plan("/", "a", free), None);
        let two = |p: &str| p == "/w/shop-a" || p == "/w/shop-a-2";
        assert_eq!(plan("/w/shop", "a", two).as_deref(), Some("/w/shop-a-3"));
        assert_eq!(plan("/w/shop", "a", |_| true), None);
        let long = plan("/w/shop", &"长".repeat(200), free).unwrap();
        assert!(Path::new(&long).file_name().unwrap().len() < 200);
    }

    #[test]
    fn saves_and_survives_a_bad_file() {
        let dir = std::env::temp_dir().join(format!("fy-repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(load(&dir), Ok(vec![]));
        save(&dir, &["/w/a", "/w/b"]).unwrap();
        assert_eq!(load(&dir), Ok(vec!["/w/a".to_string(), "/w/b".into()]));
        // 重复的、不是绝对路径的不要
        std::fs::write(dir.join(FILE), r#"{"v":1,"repos":["/w/a","/w/a","b",3]}"#).unwrap();
        assert_eq!(load(&dir), Ok(vec!["/w/a".to_string()]));
        std::fs::write(dir.join(FILE), "{").unwrap();
        assert!(load(&dir).unwrap_err().contains("repos.json.bad-"));
        assert_eq!(load(&dir), Ok(vec![]), "坏的挪走了，可以重新登记");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
