//! 新对话的文件夹落在哪个 git 工作区里。工作区号（`wt_id`）只用 `host.worktree` 给的，这里不自己算。
use crate::s;
use finyard_plugin::serde_json::Value;
use std::path::{Path, PathBuf};

/// 从这个文件夹往上找，第一个带 `.git` 的（主工作区里它是文件夹，别的工作区里是文件）。不在 git 里是 `None`。
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf)
}

/// 一个仓库的全部工作区（`host.worktree` 的 `list` 回的），和这个文件夹在哪一个里。
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub wt_id: String,
    pub list: Vec<Value>,
}

impl Place {
    /// `list` 里路径是 `cwd` 或者它的上级的那一个；一个套一个时取最里面的。
    pub fn of(cwd: &Path, list: &Value) -> Option<Place> {
        // `list` 里的路径是解开符号链接以后的
        let cwd = cwd.canonicalize().ok()?;
        let list: Vec<Value> = list["list"]
            .as_array()?
            .iter()
            .filter(|w| w["bare"] != true && w["prunable"] != true)
            .cloned()
            .collect();
        let hit = list
            .iter()
            .filter(|w| !s(w, "path").is_empty() && cwd.starts_with(s(w, "path")))
            .max_by_key(|w| s(w, "path").len())?;
        Some(Place {
            wt_id: s(hit, "wt_id").into(),
            list,
        })
    }

    pub fn current(&self) -> Option<&Value> {
        self.list.iter().find(|w| s(w, "wt_id") == self.wt_id)
    }
}

/// 一个工作区给人看的名字：分支；没有分支（游离的 HEAD）写提交的前 7 位。
pub fn wt_name(w: &Value) -> String {
    match (s(w, "branch"), s(w, "head")) {
        ("", "") => "（没有提交）".into(),
        ("", h) => format!("游离 {}", h.get(..7).unwrap_or(h)),
        (b, _) => b.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use finyard_plugin::serde_json::json;

    #[test]
    fn finds_innermost_workspace() {
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!("fy-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::create_dir_all(base.join("repo/wt/src")).unwrap();
        std::fs::write(base.join("repo/wt/.git"), "gitdir: x").unwrap();
        std::fs::create_dir_all(base.join("repo2")).unwrap();
        assert_eq!(git_root(&base.join("repo/wt/src")), Some(base.join("repo/wt")));
        assert_eq!(git_root(&base.join("repo")), Some(base.join("repo")));
        assert_eq!(git_root(&base), None);
        let p = |x: &str| base.join(x).to_string_lossy().into_owned();
        let l = json!({"list": [
            {"wt_id": "wt-a", "path": p("repo"), "branch": "main"},
            {"wt_id": "wt-b", "path": p("repo/wt"), "branch": null, "head": "0123456789"},
            {"wt_id": "wt-c", "path": p("gone"), "prunable": true},
        ]});
        let at = |x: &str| Place::of(&base.join(x), &l).map(|p| p.wt_id);
        assert_eq!(at("repo/wt/src").as_deref(), Some("wt-b"));
        assert_eq!(at("repo").as_deref(), Some("wt-a"));
        // `repo2` 只是名字以 `repo` 开头
        assert_eq!(at("repo2"), None);
        let got = Place::of(&base.join("repo/wt"), &l).unwrap();
        assert_eq!((got.list.len(), wt_name(got.current().unwrap())), (2, "游离 0123456".into()));
        assert_eq!(wt_name(&json!({"branch": "task/a"})), "task/a");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
