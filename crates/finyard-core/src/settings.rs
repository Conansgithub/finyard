//! `<根>/settings.json`：当前主题、每个插件的启用记录（B3 最后一段）。别的字段原样保留。
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::home::SetAside;

pub const DEFAULT_THEME: &str = "finyard.light";

pub struct Settings {
    path: PathBuf,
    raw: Map<String, Value>,
    /// 这次读的时候原文件读不出来：改名留底了，或者改名也失败（这次运行不写它）。
    pub bad: Option<SetAside>,
}

impl Settings {
    /// 文件没有就是空设置。读不出来（坏 JSON、不是对象、读失败）：照 A2，原文件改名成
    /// `settings.json.bad-<时间>`，用默认值，记日志。不改名的话，下次一存设置就把它盖掉，启用记录就悄悄丢了。
    /// 改名也失败：这次运行不写它（[`Settings::save`] 回错）。
    pub fn load(root: &Path) -> Settings {
        let path = root.join("settings.json");
        let (raw, bad) = match crate::home::load_or_set_aside(&path, |b| match serde_json::from_slice::<Value>(b) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err("不是 JSON 对象".into()),
            Err(e) => Err(format!("读不出来：{e}")),
        }) {
            Ok(m) => (m.unwrap_or_default(), None),
            Err(b) => (Map::new(), Some(b)),
        };
        Settings { path, raw, bad }
    }

    pub fn theme(&self) -> &str {
        self.raw.get("theme").and_then(Value::as_str).unwrap_or(DEFAULT_THEME)
    }

    pub fn set_theme(&mut self, id: &str) -> std::io::Result<()> {
        self.change(|raw| {
            raw.insert("theme".into(), Value::String(id.into()));
        })
    }

    /// 启用记录：（启用，文件夹名）。写坏了的一条当没有。
    pub fn record(&self, id: &str) -> Option<(bool, String)> {
        let r = self.raw.get("plugins")?.get(id)?;
        Some((r.get("enabled")?.as_bool()?, r.get("dir")?.as_str()?.to_string()))
    }

    /// 启用时同意过的 `uses`（P6）。内置插件、第 2 步以前的记录没有，是 `None`。
    pub fn record_uses(&self, id: &str) -> Option<Vec<String>> {
        let u = self.raw.get("plugins")?.get(id)?.get("uses")?.as_array()?;
        Some(u.iter().filter_map(|x| x.as_str().map(String::from)).collect())
    }

    /// 用户插件启用：记录里存下同意过的 `uses`（P6）。
    pub fn set_record_uses(&mut self, id: &str, dir: &str, uses: &[String]) -> std::io::Result<()> {
        self.change(|raw| {
            let plugins = raw.entry("plugins").or_insert_with(|| Value::Object(Map::new()));
            if !plugins.is_object() {
                *plugins = Value::Object(Map::new());
            }
            plugins
                .as_object_mut()
                .expect("刚设成对象")
                .insert(id.into(), serde_json::json!({"enabled": true, "dir": dir, "uses": uses}));
        })
    }

    /// 全部启用记录的 `id`。
    pub fn record_ids(&self) -> Vec<String> {
        self.raw
            .get("plugins")
            .and_then(Value::as_object)
            .map_or(vec![], |m| m.keys().cloned().collect())
    }

    pub fn set_record(&mut self, id: &str, enabled: bool, dir: &str) -> std::io::Result<()> {
        let uses = self.raw.get("plugins").and_then(|p| p.get(id)).and_then(|r| r.get("uses")).cloned();
        self.change(|raw| {
            let plugins = raw.entry("plugins").or_insert_with(|| Value::Object(Map::new()));
            if !plugins.is_object() {
                *plugins = Value::Object(Map::new());
            }
            plugins
                .as_object_mut()
                .expect("刚设成对象")
                .insert(id.into(), serde_json::json!({"enabled": enabled, "dir": dir}));
            // 同意过的 uses 停用时留着（P6）：再启用不用重问，除非清单多写了
            if let Some(u) = uses {
                plugins[id]["uses"] = u;
            }
        })
    }

    /// 删掉一条启用记录（「不在了」时点停用，B3）。
    pub fn remove_record(&mut self, id: &str) -> std::io::Result<()> {
        self.change(|raw| {
            if let Some(m) = raw.get_mut("plugins").and_then(Value::as_object_mut) {
                m.remove(id);
            }
        })
    }

    /// 在一份拷贝上改、存盘，存成了才换掉内存里的（审查 2-5）。存不成：内存照旧，回错。
    fn change(&mut self, f: impl FnOnce(&mut Map<String, Value>)) -> std::io::Result<()> {
        let mut raw = self.raw.clone();
        f(&mut raw);
        self.save(&raw)?;
        self.raw = raw;
        Ok(())
    }

    fn save(&self, raw: &Map<String, Value>) -> std::io::Result<()> {
        if let Some(SetAside::Stuck(why)) = &self.bad {
            return Err(std::io::Error::other(format!("启动时原文件读不出来、也没能改名（{why}），这次运行不写它")));
        }
        let bytes = serde_json::to_vec_pretty(raw).map_err(std::io::Error::other)?;
        crate::home::write_atomic(&self.path, &bytes)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn theme_roundtrip_keeps_other_fields() {
        let dir = std::env::temp_dir().join(format!("fy-set-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"plugins":{"x":{"enabled":true}}}"#).unwrap();
        let mut s = super::Settings::load(&dir);
        assert_eq!(s.theme(), super::DEFAULT_THEME);
        s.set_theme("finyard.dark").unwrap();
        let s = super::Settings::load(&dir);
        assert_eq!(s.theme(), "finyard.dark");
        assert!(s.raw.contains_key("plugins"));
        let mut s = s;
        s.set_record("y", false, "ydir").unwrap();
        let s = super::Settings::load(&dir);
        assert_eq!(s.record("y"), Some((false, "ydir".into())));
        assert_eq!(s.record("x"), None); // 缺 dir 的当没有
        assert_eq!(s.theme(), "finyard.dark");
        assert!(s.bad.is_none());
        // 半截的 JSON：改名留着，按空设置用，之后存设置不会盖掉它
        std::fs::write(dir.join("settings.json"), r#"{"plugins":{"x""#).unwrap();
        let mut s = super::Settings::load(&dir);
        let Some(super::SetAside::Moved(bad)) = s.bad.clone() else { panic!() };
        assert!(bad.file_name().unwrap().to_str().unwrap().starts_with("settings.json.bad-"));
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), r#"{"plugins":{"x""#);
        assert_eq!(s.record_ids().len(), 0);
        s.set_theme("finyard.dark").unwrap();
        assert!(bad.exists() && super::Settings::load(&dir).bad.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 任务 21（审查 2-5）：存盘失败时内存照旧。（审查 2-4）改名也失败：这次运行不写，原文件不动。
    #[test]
    fn failed_save_keeps_memory_and_stuck_never_writes() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let dir = std::env::temp_dir().join(format!("fy-set-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = super::Settings::load(&dir);
        s.set_record("a", true, "a").unwrap();
        mode(&dir, 0o500);
        let r = (s.set_record("a", false, "a"), s.set_theme("x"), s.remove_record("a"));
        mode(&dir, 0o700);
        assert!(r.0.is_err() && r.1.is_err() && r.2.is_err());
        assert_eq!((s.record("a"), s.theme()), (Some((true, "a".into())), super::DEFAULT_THEME));
        // 读不出来、改名也失败
        mode(&dir.join("settings.json"), 0o000);
        mode(&dir, 0o500);
        let mut s = super::Settings::load(&dir);
        mode(&dir, 0o700);
        assert!(matches!(s.bad, Some(super::SetAside::Stuck(_))));
        assert!(s.set_theme("x").is_err(), "改名失败以后还写了");
        mode(&dir.join("settings.json"), 0o600);
        assert_eq!(super::Settings::load(&dir).record("a"), Some((true, "a".into())));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
