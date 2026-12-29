//! 零一等公民的外部代理目录与启动配置：
//! 所有外部编程代理平等经 ACP（本机 `PATH` 自动探测 + 官方 ACP 注册表 + 本地 `agents.json`）接入；
//! 内置纯 Rust `freehand` 仅作为列表末尾的普通可选兜底（`builtin_fallback`），绝不抢占默认位。
//! 只写怎么起它，不碰它自己的配置文件：登录、模型、权限规则、它自己挂的 MCP 都照人在终端里用它时的样子。
use crate::driver::{Log, Opener};
use crate::{acp, freehand, proc, registry};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 代理来源分类（供 `catalog` 返回给代理管理界面）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// 来源一：本机登录 shell `PATH` 自动探测到的外部 ACP CLI
    PathDetected,
    /// 来源二：官方 ACP 注册表（已安装或可安装目录项）
    Registry,
    /// 来源三：本地 `agents.json` 自定义配置
    Custom,
    /// 内置纯 Rust 兜底（`freehand`），永远排在外部代理之后，绝不自动占默认位
    BuiltinFallback,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::PathDetected => "path_detected",
            SourceKind::Registry => "registry",
            SourceKind::Custom => "custom",
            SourceKind::BuiltinFallback => "builtin_fallback",
        }
    }
}

#[derive(Clone)]
pub struct Backend {
    /// `start` 的 `backend`、`info` 的 `backends` 里的名字
    pub name: String,
    /// 给人看的
    pub title: String,
    /// 可执行文件叫什么，按先后在登录 shell 的 `PATH` 里找
    pub bins: Vec<String>,
    /// 指定了就用它，不找
    pub bin: Option<PathBuf>,
    pub args: Vec<String>,
    /// 环境变量 → 程序名：在 `PATH` 里找得到就把它的路径设进去
    pub env_bins: Vec<(String, String)>,
    /// 找不到时告诉人怎么办
    pub missing: String,
    /// 没登录时告诉人怎么办
    pub login: String,
    /// 怎么接：[`acp`]，或者另写一个 [`crate::driver::Driver`]，在这里指过去
    pub open: Opener,
    /// 就在本插件里跑：没有可执行文件要找，协调工具由它自己连，不用 `finyard-mcp`
    pub inside: bool,
    /// 代理来源分类
    pub source: SourceKind,
    /// 本机是否已安装可执行文件（或内置兜底 `inside`）
    pub installed: bool,
    /// 是否启用并进入活跃后端列表
    pub enabled: bool,
    /// 已探测或已安装的绝对路径
    pub bin_path: Option<PathBuf>,
    /// 启动来源方式：`installed` / `path` / `npx` / `uvx` / `custom` / `builtin` / `env`
    pub via: Option<String>,
    /// `agents.json`、官方注册表添的，见 [`registry`]。内置兜底不用管，写 `Default::default()`
    pub extra: registry::Extra,
}

/// 离线常见 ACP CLI 无特权探测条目（按 id 字典序排列，任何一家都没有特权）。
#[derive(Debug, Clone, Copy)]
pub struct PathProbe {
    pub id: &'static str,
    pub title: &'static str,
    pub bins: &'static [&'static str],
    pub args: &'static [&'static str],
    pub login: &'static str,
}

pub const PATH_PROBES: &[PathProbe] = &[
    PathProbe {
        id: "agy",
        title: "agy",
        bins: &["agy"],
        args: &["acp"],
        login: "agy 没登录：在终端里跑一次 `agy login`，再发一次",
    },
    PathProbe {
        id: "claude-acp",
        title: "Claude Agent",
        bins: &["claude-agent-acp", "claude-code-acp"],
        args: &[],
        login: "Claude Agent 没登录：照它自己的说明在终端里登录，再发一次",
    },
    PathProbe {
        id: "codex-acp",
        title: "Codex",
        bins: &["codex-acp"],
        args: &[],
        login: "Codex 没登录：照它自己的说明在终端里登录，再发一次",
    },
    PathProbe {
        id: "gemini-cli",
        title: "Gemini CLI",
        bins: &["gemini"],
        args: &["--experimental-acp"],
        login: "Gemini CLI 没登录：照它自己的说明在终端里登录，再发一次",
    },
    PathProbe {
        id: "goose",
        title: "Goose",
        bins: &["goose"],
        args: &["acp"],
        login: "Goose 没登录：照它自己的说明在终端里登录，再发一次",
    },
    PathProbe {
        id: "opencode",
        title: "OpenCode",
        bins: &["opencode"],
        args: &["acp"],
        login: "OpenCode 没登录：照它自己的说明在终端里登录，再发一次",
    },
    PathProbe {
        id: "pi-acp",
        title: "Pi",
        bins: &["pi-acp"],
        args: &[],
        login: "Pi 没登录：照它自己的说明在终端里登录，再发一次",
    },
];

/// 内置纯 Rust 兜底后端 `freehand`。永远排在合并后的外部代理末尾，绝不自动占默认位。
pub fn builtin_fallback() -> Backend {
    Backend {
        name: freehand::NAME.into(),
        title: freehand::NAME.into(),
        bins: vec![],
        bin: None,
        args: vec![],
        env_bins: vec![],
        missing: String::new(),
        login: "freehand 没登录：发一句 /login，用 ChatGPT 账号登录".into(),
        open: freehand::open,
        inside: true,
        source: SourceKind::BuiltinFallback,
        installed: true,
        enabled: true,
        bin_path: None,
        via: Some("builtin".into()),
        extra: Default::default(),
    }
}

/// 供 `catalog` 方法返回的单条目录快照。
#[derive(Debug, Clone)]
pub struct CatalogItem {
    pub name: String,
    pub title: String,
    pub source: SourceKind,
    pub installed: bool,
    pub enabled: bool,
    pub via: Option<String>,
    pub bin_path: Option<String>,
    pub missing: String,
    pub login: String,
    pub is_default: bool,
    pub version: Option<String>,
    pub description: Option<String>,
    pub can_install: bool,
    pub has_sha256: bool,
    pub custom: Option<Value>,
}

impl CatalogItem {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "name": self.name,
            "id": self.name,
            "title": self.title,
            "source": self.source.as_str(),
            "installed": self.installed,
            "enabled": self.enabled,
            "via": self.via,
            "bin_path": self.bin_path,
            "missing": self.missing,
            "login": self.login,
            "is_default": self.is_default,
            "can_install": self.can_install,
            "has_sha256": self.has_sha256,
        });
        if let Some(ver) = &self.version {
            v["version"] = ver.clone().into();
        }
        if let Some(desc) = &self.description
            && !desc.is_empty()
        {
            v["description"] = desc.clone().into();
        }
        if let Some(c) = &self.custom {
            v["custom"] = c.clone();
        }
        v
    }
}

/// 三源平等合并后的结果：活跃后端表 + 显式默认 + 完整只读目录。
pub struct ResolvedCatalog {
    /// 活跃且已启用的后端（外部代理在前，末尾为可选兜底 `freehand`，总量 <= `MAX_BACKENDS`）
    pub backends: Vec<Backend>,
    /// 用户显式保存的默认后端名（仅当存在于 `backends` 时为 `Some`，否则 `None`）
    pub default_backend: Option<String>,
    /// 注册表缓存拉取时间（Unix 秒）
    pub registry_cached_at: Option<u64>,
    /// 登录 shell `PATH` 是否已就绪
    pub path_ready: bool,
    /// 供 `catalog` 返回的完整目录（含未安装与已停用项，`freehand` 永远在末尾）
    pub items: Vec<CatalogItem>,
}

impl ResolvedCatalog {
    pub fn to_json(&self) -> Value {
        let items: Vec<Value> = self.items.iter().map(CatalogItem::to_json).collect();
        json!({
            "default_backend": self.default_backend,
            "path_ready": self.path_ready,
            "registry_cached_at": self.registry_cached_at,
            "max_backends": registry::MAX_BACKENDS,
            "active_count": self.backends.len(),
            "items": items,
        })
    }
}

/// 从离线探测表构造一个 `PathDetected` 后端。
fn from_probe(p: &PathProbe, hit: Option<PathBuf>) -> Backend {
    let bin_desc = p.bins.join(" / ");
    Backend {
        name: p.id.into(),
        title: p.title.into(),
        bins: p.bins.iter().map(|s| s.to_string()).collect(),
        bin: None,
        args: p.args.iter().map(|s| s.to_string()).collect(),
        env_bins: vec![],
        missing: format!("找不到 {bin_desc}。终端里能用的话，确认它在登录 shell 的 PATH 里，或在代理管理里配置路径"),
        login: p.login.into(),
        open: acp::open,
        inside: false,
        source: SourceKind::PathDetected,
        installed: hit.is_some(),
        enabled: hit.is_some(),
        bin_path: hit.clone(),
        via: hit.map(|_| "path".into()),
        extra: Default::default(),
    }
}

/// 在 `path` 里按 `PathProbe` 找可执行文件，过滤 `NOT_AGENTS`。
fn probe_hit(p: &PathProbe, path: &str) -> Option<PathBuf> {
    p.bins.iter().filter(|b| !registry::is_not_agent(b)).find_map(|b| proc::find_in_path(b, path))
}

/// 按环境变量 `FINYARD_ACP_<NAME>_BIN` / `_ARGS` 覆盖指定后端。返回是否命中了覆写。
fn apply_env_override(b: &mut Backend, log: &Log) -> bool {
    let env_name = b.name.to_ascii_uppercase().replace(['-', '.'], "_");
    let key = |k: &str| format!("FINYARD_ACP_{env_name}_{k}");
    let (bin_k, args_k) = (key("BIN"), key("ARGS"));
    let mut touched = false;
    if let Some(p) = std::env::var_os(&bin_k).filter(|v| !v.is_empty()) {
        let abs = proc::absolute(&PathBuf::from(p));
        b.installed = proc::is_exec(&abs);
        b.bin_path = Some(abs.clone());
        b.bin = Some(abs);
        b.via = Some("env".into());
        touched = true;
    }
    if let Ok(s) = std::env::var(&args_k)
        && !s.is_empty()
    {
        match serde_json::from_str(&s) {
            Ok(v) => {
                b.args = v;
                touched = true;
            }
            Err(e) => log(&format!("{args_k} 不是字符串的 JSON 数组（{e}），不用")),
        }
    }
    touched
}

/// 扫描环境变量里用户显式提供的 `FINYARD_ACP_<NAME>_BIN`（零特权，支持任意合法后端名）。
fn env_declared_names() -> Vec<String> {
    let mut out = BTreeSet::new();
    for (k, v) in std::env::vars_os() {
        if v.is_empty() {
            continue;
        }
        let Some(k) = k.to_str() else { continue };
        let Some(mid) = k.strip_prefix("FINYARD_ACP_").and_then(|s| s.strip_suffix("_BIN")) else {
            continue;
        };
        if mid.is_empty() {
            continue;
        }
        let name = mid.to_ascii_lowercase().replace('_', "-");
        if registry::id_ok(&name) && name != freehand::NAME {
            out.insert(name);
        }
    }
    out.into_iter().collect()
}

/// 构造 `custom` 字段的脱敏视图（绝不暴露 `env` 的密钥值，只列键名）。
fn custom_summary(l: &registry::LocalAgent) -> Value {
    let env_keys: Vec<&str> = l.env.0.iter().map(|(k, _)| k.as_str()).collect();
    json!({
        "enabled": l.enabled,
        "name": l.name,
        "command": l.command,
        "args": l.args,
        "extra_args": l.extra_args,
        "env_keys": env_keys,
    })
}

/// 根据当前 `path` 填充单个后端的 `installed`、`bin_path`、`via`、`missing` 运行态信息。
fn inspect_backend(b: &mut Backend, path: &str) {
    if b.inside {
        b.installed = true;
        b.bin_path = None;
        b.via = Some("builtin".into());
        return;
    }
    if let Some(d) = &b.extra.dist {
        match d.launch(path) {
            Ok(l) => {
                b.installed = true;
                b.bin_path = Some(l.bin);
                b.via = Some(l.via.as_str().into());
                b.missing.clear();
            }
            Err(why) => {
                b.installed = false;
                b.bin_path = None;
                b.via = None;
                b.missing = why;
            }
        }
        return;
    }
    if let Some(bin) = &b.bin {
        let ok = proc::is_exec(bin);
        b.installed = ok;
        b.bin_path = Some(bin.clone());
        if b.via.is_none() {
            b.via = Some("custom".into());
        }
        if !ok && b.missing.is_empty() {
            b.missing = format!("找不到可执行文件 {}", bin.display());
        }
        return;
    }
    if let Some(hit) = b.bins.iter().find_map(|n| proc::find_in_path(n, path)) {
        b.installed = true;
        b.bin_path = Some(hit);
        if b.via.is_none() {
            b.via = Some("path".into());
        }
    } else {
        b.installed = false;
        b.bin_path = None;
        if b.via.as_deref() == Some("path") {
            b.via = None;
        }
    }
}

/// 合并三源（本机登录 shell `PATH` 探测 + 官方 ACP 注册表缓存 + 本地 `agents.json`）与末尾兜底 `freehand`。
/// 纯只读，绝不联网、绝不拉起外部进程。
pub fn resolve_catalog(dir: &Path, agents_file: &Path, path: &str, path_ready: bool, apply_env: bool, log: &Log) -> ResolvedCatalog {
    let cat = registry::Catalog::load(dir, agents_file, log);
    let platforms = cat.platforms();
    let reg_of = |id: &str| cat.registry.iter().find(|a| a.id == id);
    let probe_of = |id: &str| PATH_PROBES.iter().find(|p| p.id == id);

    // 1. 收集外部活跃代理：
    //    (a) agents.json 显式声明（保持用户声明顺序，不被挤出 32 上限）；
    //    (b) 本机已安装（registry bin/）或本机 PATH 探测命中（注册表 binary cmd + 离线探测表）+ 环境变量显式覆写，
    //        按 id 字典序平等排序（零一等公民特权）；
    //    (c) registry.all == true 时补入其余注册表项。
    let mut active_ext: Vec<Backend> = vec![];
    let mut disabled_items: Vec<CatalogItem> = vec![];
    let mut seen_ext: BTreeSet<String> = BTreeSet::new();

    // (a) agents.json 显式声明的外部代理
    for (id, entry) in &cat.local.agents {
        if id == freehand::NAME || !seen_ext.insert(id.clone()) {
            continue;
        }
        match entry {
            Err(why) => {
                let mut b = registry::broken(id, why);
                b.source = SourceKind::Custom;
                active_ext.push(b);
            }
            Ok(l) if !l.enabled => {
                // 停用了：不进活跃列表，进 catalog 目录标注 enabled = false
                let reg = reg_of(id);
                let probe = probe_of(id);
                let target = reg.and_then(|a| a.distribution.target_for(platforms));
                let reg_inst = reg.zip(target).and_then(|(a, t)| a.installed(dir, t).ok().flatten());
                let path_hit = target.and_then(|t| t.on_path(path)).or_else(|| probe.and_then(|p| probe_hit(p, path)));
                let bin_path = reg_inst.clone().or(path_hit);
                let source = if l.command.is_some() {
                    SourceKind::Custom
                } else if reg.is_some() {
                    SourceKind::Registry
                } else if probe.is_some() {
                    SourceKind::PathDetected
                } else {
                    SourceKind::Custom
                };
                disabled_items.push(CatalogItem {
                    name: id.clone(),
                    title: l
                        .name
                        .clone()
                        .or_else(|| reg.map(|a| a.name.clone()))
                        .or_else(|| probe.map(|p| p.title.into()))
                        .unwrap_or_else(|| id.clone()),
                    source,
                    installed: bin_path.is_some(),
                    enabled: false,
                    via: if reg_inst.is_some() {
                        Some("installed".into())
                    } else if bin_path.is_some() {
                        Some("path".into())
                    } else {
                        None
                    },
                    bin_path: bin_path.map(|p| p.display().to_string()),
                    missing: String::new(),
                    login: probe
                        .map(|p| p.login.into())
                        .unwrap_or_else(|| format!("{id} 没登录：照它自己的说明在终端里登录，再发一次")),
                    is_default: false,
                    version: reg.map(|a| a.version.clone()),
                    description: reg.map(|a| a.description.clone()),
                    can_install: target.is_some(),
                    has_sha256: target.is_some_and(|t| t.sha256.is_some()),
                    custom: Some(custom_summary(l)),
                });
            }
            Ok(l) => {
                let mut b = if l.command.is_some() {
                    cat.get_with_path(id, true).unwrap_or_else(|| {
                        let mut x = registry::blank(id);
                        l.put(&mut x);
                        x
                    })
                } else if reg_of(id).is_some() {
                    cat.get_with_path(id, true).unwrap()
                } else if let Some(p) = probe_of(id) {
                    let mut x = from_probe(p, probe_hit(p, path));
                    l.put(&mut x);
                    x.enabled = true;
                    x
                } else {
                    cat.get_with_path(id, true).unwrap()
                };
                if apply_env {
                    apply_env_override(&mut b, log);
                }
                inspect_backend(&mut b, path);
                active_ext.push(b);
            }
        }
    }

    // (b) 平等发现：注册表已装 / 注册表二进制在 PATH / 离线探测表在 PATH / 环境变量显式提供
    let mut discovered: Vec<Backend> = vec![];
    // b1. 注册表里本机已装或在 PATH 命中 binary cmd 的（绝不自动启用未装的 npx/uvx）
    for a in &cat.registry {
        if a.id == freehand::NAME || seen_ext.contains(&a.id) {
            continue;
        }
        let Some(t) = a.distribution.target_for(platforms) else {
            continue;
        };
        let inst = matches!(a.installed(dir, t), Ok(Some(_)));
        let on_path = !inst && t.on_path(path).is_some();
        if inst || on_path {
            seen_ext.insert(a.id.clone());
            if let Some(mut b) = cat.get_with_path(&a.id, true) {
                if on_path {
                    b.source = SourceKind::PathDetected;
                }
                if apply_env {
                    apply_env_override(&mut b, log);
                }
                inspect_backend(&mut b, path);
                discovered.push(b);
            }
        }
    }

    // b2. 离线常见 ACP CLI 探测表（过滤 NOT_AGENTS）
    for p in PATH_PROBES {
        if p.id == freehand::NAME || seen_ext.contains(p.id) {
            continue;
        }
        if let Some(hit) = probe_hit(p, path) {
            seen_ext.insert(p.id.into());
            let mut b = from_probe(p, Some(hit));
            if apply_env {
                apply_env_override(&mut b, log);
            }
            inspect_backend(&mut b, path);
            discovered.push(b);
        }
    }

    // b3. 环境变量 FINYARD_ACP_<NAME>_BIN 显式覆写（兼容测试与用户手工覆写，零硬编码特权）
    if apply_env {
        for name in env_declared_names() {
            if seen_ext.contains(&name) {
                continue;
            }
            seen_ext.insert(name.clone());
            let mut b = if let Some(p) = probe_of(&name) {
                from_probe(p, None)
            } else {
                registry::blank(&name)
            };
            b.source = SourceKind::Custom;
            b.enabled = true;
            apply_env_override(&mut b, log);
            inspect_backend(&mut b, path);
            discovered.push(b);
        }
    }

    // 零特权排序：所有自动发现的外部代理按 name 字典序升序排列
    discovered.sort_by(|a, b| a.name.cmp(&b.name));
    active_ext.extend(discovered);

    // (c) registry.all == true 时补入其余注册表条目
    if cat.local.all {
        for a in &cat.registry {
            if a.id == freehand::NAME || !seen_ext.insert(a.id.clone()) {
                continue;
            }
            if let Some(mut b) = cat.get_with_path(&a.id, true) {
                if apply_env {
                    apply_env_override(&mut b, log);
                }
                inspect_backend(&mut b, path);
                active_ext.push(b);
            }
        }
    }

    // 2. 处理末尾兜底 freehand（builtin_fallback）：永远排在外部代理之后
    let mut fb_backend: Option<Backend> = None;
    let mut fb_disabled_item: Option<CatalogItem> = None;
    match cat.local.get(freehand::NAME) {
        Some(Err(why)) => {
            let mut b = registry::broken(freehand::NAME, why);
            b.source = SourceKind::BuiltinFallback;
            fb_backend = Some(b);
        }
        Some(Ok(l)) if !l.enabled => {
            let fb = builtin_fallback();
            fb_disabled_item = Some(CatalogItem {
                name: fb.name,
                title: l.name.clone().unwrap_or(fb.title),
                source: SourceKind::BuiltinFallback,
                installed: true,
                enabled: false,
                via: Some("builtin".into()),
                bin_path: None,
                missing: String::new(),
                login: fb.login,
                is_default: false,
                version: None,
                description: Some("内置纯 Rust 兜底代理（不抢占默认位）".into()),
                can_install: false,
                has_sha256: false,
                custom: Some(custom_summary(l)),
            });
        }
        Some(Ok(l)) => {
            let mut fb = builtin_fallback();
            l.put(&mut fb);
            if l.command.is_some() {
                fb.source = SourceKind::Custom;
                fb.via = Some("custom".into());
            }
            if apply_env {
                apply_env_override(&mut fb, log);
            }
            inspect_backend(&mut fb, path);
            fb_backend = Some(fb);
        }
        None => {
            let mut fb = builtin_fallback();
            if apply_env {
                apply_env_override(&mut fb, log);
            }
            inspect_backend(&mut fb, path);
            fb_backend = Some(fb);
        }
    }

    // 3. 守住 MAX_BACKENDS = 32 上限：若 freehand 启用，预留最后一个席位放末尾
    let max_ext = registry::MAX_BACKENDS.saturating_sub(usize::from(fb_backend.is_some()));
    let mut overflow: Vec<Backend> = vec![];
    if active_ext.len() > max_ext {
        overflow = active_ext.split_off(max_ext);
        let left: Vec<&str> = overflow.iter().map(|b| b.name.as_str()).collect();
        log(&format!(
            "代理最多列 {} 个，这些没列：{}。要用哪个，在 {} 里点名",
            registry::MAX_BACKENDS,
            left.join("、"),
            registry::AGENTS
        ));
    }

    let mut backends = active_ext;
    if let Some(fb) = fb_backend {
        backends.push(fb);
    }

    // 4. 校验显式 default_backend：仅当在最终活跃 backends 中时有效，否则为 None
    let default_backend = cat.local.default_backend.clone().filter(|d| backends.iter().any(|b| b.name == *d));

    // 5. 构建完整 catalog 目录列表（活跃外部 -> 超限未列 -> 已停用 -> 注册表未装 -> 未命中探测 -> 末尾 freehand）
    let mut items: Vec<CatalogItem> = vec![];
    let mut fb_item: Option<CatalogItem> = fb_disabled_item;

    let backend_to_item = |b: &Backend, enabled: bool, extra_missing: Option<String>| -> CatalogItem {
        let reg = reg_of(&b.name);
        let target = reg.and_then(|a| a.distribution.target_for(platforms));
        let local = cat.local.get(&b.name).and_then(|r| r.as_ref().ok());
        let is_default = enabled && default_backend.as_deref() == Some(b.name.as_str());
        CatalogItem {
            name: b.name.clone(),
            title: b.title.clone(),
            source: b.source,
            installed: b.installed,
            enabled,
            via: b.via.clone(),
            bin_path: b.bin_path.as_ref().map(|p| p.display().to_string()),
            missing: extra_missing.unwrap_or_else(|| b.missing.clone()),
            login: b.login.clone(),
            is_default,
            version: reg.map(|a| a.version.clone()),
            description: if b.name == freehand::NAME && b.inside {
                Some("内置纯 Rust 兜底代理（不抢占默认位）".into())
            } else {
                reg.map(|a| a.description.clone())
            },
            can_install: target.is_some(),
            has_sha256: target.is_some_and(|t| t.sha256.is_some()),
            custom: local.map(custom_summary),
        }
    };

    for b in &backends {
        let item = backend_to_item(b, true, None);
        if b.name == freehand::NAME {
            fb_item = Some(item);
        } else {
            items.push(item);
        }
    }
    for b in &overflow {
        items.push(backend_to_item(b, false, Some(format!("超过同时启用上限（{} 个）", registry::MAX_BACKENDS))));
    }
    items.extend(disabled_items);

    // 注册表里未启用且未出现在上述列表中的条目（例如未安装的 binary 或未点名的 npx/uvx）
    let mut listed: BTreeSet<String> = items.iter().map(|i| i.name.clone()).collect();
    listed.insert(freehand::NAME.into());
    for a in &cat.registry {
        if !listed.insert(a.id.clone()) {
            continue;
        }
        let target = a.distribution.target_for(platforms);
        let missing = match a.resolve(dir, platforms, path, None) {
            Ok(_) => String::new(),
            Err(m) => m.to_string(),
        };
        items.push(CatalogItem {
            name: a.id.clone(),
            title: a.name.clone(),
            source: SourceKind::Registry,
            installed: false,
            enabled: false,
            via: None,
            bin_path: None,
            missing,
            login: format!("{} 没登录：照它自己的说明在终端里登录，再发一次", a.name),
            is_default: false,
            version: Some(a.version.clone()),
            description: Some(a.description.clone()),
            can_install: target.is_some(),
            has_sha256: target.is_some_and(|t| t.sha256.is_some()),
            custom: None,
        });
    }

    // 离线常见 ACP CLI 探测表中未命中的项（目录里可见但 installed = false, enabled = false）
    for p in PATH_PROBES {
        if !listed.insert(p.id.into()) {
            continue;
        }
        let b = from_probe(p, None);
        items.push(CatalogItem {
            name: b.name,
            title: b.title,
            source: SourceKind::PathDetected,
            installed: false,
            enabled: false,
            via: None,
            bin_path: None,
            missing: b.missing,
            login: b.login,
            is_default: false,
            version: None,
            description: None,
            can_install: false,
            has_sha256: false,
            custom: None,
        });
    }

    // 末尾始终放置内置兜底 freehand
    if let Some(fb) = fb_item {
        items.push(fb);
    }

    ResolvedCatalog {
        backends,
        default_backend,
        registry_cached_at: cat.registry_fetched_at,
        path_ready,
        items,
    }
}

/// 按插件环境变量与数据目录解析当前可用后端（兼容入口：不联网、不等登录 shell）。
pub fn from_env(log: &Log) -> Vec<Backend> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let path = std::env::var("PATH").unwrap_or_default();
    let Some(dir) = var("FINYARD_DATA_DIR") else {
        let mut out = vec![];
        for p in PATH_PROBES {
            if let Some(hit) = probe_hit(p, &path) {
                let mut b = from_probe(p, Some(hit));
                apply_env_override(&mut b, log);
                out.push(b);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        let mut fb = builtin_fallback();
        apply_env_override(&mut fb, log);
        out.push(fb);
        return out;
    };
    let agents = var("FINYARD_ACP_AGENTS_FILE").unwrap_or_else(|| dir.join(registry::AGENTS));
    let resolved = resolve_catalog(&dir, &agents, &path, true, true, log);
    // 兼容旧的 agents.json `registry.refresh: true` 后台刷新选项
    let cat = registry::Catalog::load(&dir, &agents, log);
    if cat.local.refresh {
        let log = log.clone();
        let job = move || drop(registry::refresh(&dir, &registry::CurlFetcher, registry::now_secs(), &log));
        let _ = std::thread::Builder::new().name("finyard-acp-registry".into()).spawn(job);
    }
    resolved.backends
}

impl Backend {
    /// 在 `path` 里找到可执行文件，和要另设的环境变量。找不到回给人看的原因。
    pub fn find(&self, path: &str) -> Result<(PathBuf, Vec<(String, String)>), String> {
        if self.inside {
            return Ok((PathBuf::new(), self.extra.env.0.clone()));
        }
        if let Some(d) = &self.extra.dist {
            return d.find(path);
        }
        let bin = match &self.bin {
            Some(b) => b.clone(),
            None => self.bins.iter().find_map(|b| proc::find_in_path(b, path)).ok_or_else(|| self.missing.clone())?,
        };
        let env = self
            .env_bins
            .iter()
            .filter_map(|(k, b)| Some((k.clone(), proc::find_in_path(b, path)?.to_str()?.to_string())))
            .chain(self.extra.env.0.iter().cloned())
            .collect();
        Ok((bin, env))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    #[test]
    fn fallback_and_lookup() {
        let fb = builtin_fallback();
        assert_eq!(fb.name, "freehand");
        assert!(fb.inside && fb.source == SourceKind::BuiltinFallback && fb.installed);
        assert!(finyard_plugin::proto::short_ok(&fb.name));
        assert!(fb.find("/nonexistent-finyard").is_ok(), "内置兜底不用装外部程序");

        let probe = PATH_PROBES.iter().find(|p| p.id == "pi-acp").unwrap();
        let b = from_probe(probe, None);
        let why = b.find("/nonexistent-finyard").unwrap_err();
        assert!(why.starts_with("找不到"), "{why}");
        let sh = Backend {
            bins: vec!["no-such-fy".into(), "sh".into()],
            env_bins: vec![("X_BIN".into(), "ls".into()), ("Y_BIN".into(), "no-such-fy".into())],
            ..b
        };
        let (bin, env) = sh.find("/bin").unwrap();
        assert_eq!(bin, PathBuf::from("/bin/sh"));
        assert_eq!(env, [("X_BIN".to_string(), "/bin/ls".to_string())], "找不到的不设");
    }

    #[test]
    fn empty_env_has_no_default_and_freehand_is_last() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("fya-be-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log: Log = Arc::new(|_| {});
        let res = resolve_catalog(&dir, &dir.join("agents.json"), "/nonexistent-finyard", true, false, &log);
        assert_eq!(res.default_backend, None, "空环境严禁隐式默认");
        assert_eq!(res.backends.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["freehand"]);
        let last = res.items.last().unwrap();
        assert_eq!(last.name, "freehand");
        assert_eq!(last.source, SourceKind::BuiltinFallback);
        assert!(!last.is_default);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_detection_is_equal_and_filters_interpreters() {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("fya-be-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for n in ["pi-acp", "codex-acp", "agy", "node", "python", "python3"] {
            let p = bin.join(n);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let log: Log = Arc::new(|_| {});
        let res = resolve_catalog(&dir, &dir.join("agents.json"), &bin.display().to_string(), true, false, &log);
        assert_eq!(res.default_backend, None, "探测到多个代理也不自动设默认");
        let names: Vec<&str> = res.backends.iter().map(|b| b.name.as_str()).collect();
        // 字典序平等排列，freehand 永远在末尾，解释器不入列
        assert_eq!(names, ["agy", "codex-acp", "pi-acp", "freehand"]);
        assert!(res.backends[..3].iter().all(|b| b.source == SourceKind::PathDetected && b.installed));
        assert_eq!(res.backends[3].source, SourceKind::BuiltinFallback);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
