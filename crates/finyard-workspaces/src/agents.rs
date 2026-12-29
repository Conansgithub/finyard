//! 「代理管理」面板的数据模型、输入校验与声明式界面构建（复用 `finyard.workspaces` 进程，不新增第 9 个常驻进程）。
//!
//! 消费 `finyard.acp` 的 `agent` v1.2 四个管理方法：
//! - `catalog`（纯只读目录）
//! - `refresh_catalog`（本机 PATH 离线重扫 / 按需联网刷新官方注册表）
//! - `install_backend`（安全校验安装，无 SHA-256 必须先模态确认再传 `allow_unverified: true`）
//! - `configure_backend`（`set_default` / `set_enabled` / `upsert_custom` / `remove_custom`）
//!
//! 严格遵守零一等公民原则与隐私红线：
//! - 未显式设置 `default_backend` 时绝不拿首项冒充；
//! - `freehand` 永远固定在末尾的「内置可选兜底」分组；
//! - 自定义代理环境变量仅展示键名（`env_keys`），绝不回显或泄露密钥值。

use finyard_chat::clock;
use finyard_plugin::proto::short_ok;
use finyard_plugin::serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// 官方注册表未安装项默认最多直接展示多少条（防大注册表逼近声明式树 500 节点上限）。
pub const REGISTRY_FOLD_LIMIT: usize = 16;

/// 本地 `agents.json` 自定义条目的只读摘要（严禁包含环境变量值）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomSnap {
    pub enabled: bool,
    pub name: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub extra_args: Vec<String>,
    pub env_keys: Vec<String>,
}

/// 单条代理目录项快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentItem {
    pub id: String,
    pub title: String,
    /// `path_detected` | `registry` | `custom` | `builtin_fallback`
    pub source: String,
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
    pub custom: Option<CustomSnap>,
}

/// `finyard.acp` `catalog` 回包的解析快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSnap {
    pub default_backend: Option<String>,
    pub path_ready: bool,
    pub registry_cached_at: Option<u64>,
    pub max_backends: u64,
    pub active_count: u64,
    pub items: Vec<AgentItem>,
}

impl Default for CatalogSnap {
    fn default() -> Self {
        Self {
            default_backend: None,
            path_ready: false,
            registry_cached_at: None,
            max_backends: 32,
            active_count: 0,
            items: Vec::new(),
        }
    }
}

impl CatalogSnap {
    pub fn from_value(v: &Value) -> Self {
        let opt_str = |obj: &Value, k: &str| obj.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let str_list = |obj: &Value, k: &str| -> Vec<String> {
            obj.get(k)
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default()
        };

        let items = v
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|it| {
                        let id = opt_str(it, "id").or_else(|| opt_str(it, "name"))?;
                        let title = opt_str(it, "title").unwrap_or_else(|| id.clone());
                        let custom = it.get("custom").filter(|c| c.is_object()).map(|c| CustomSnap {
                            enabled: c.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                            name: opt_str(c, "name"),
                            command: opt_str(c, "command"),
                            args: str_list(c, "args"),
                            extra_args: str_list(c, "extra_args"),
                            env_keys: str_list(c, "env_keys"),
                        });
                        Some(AgentItem {
                            id,
                            title,
                            source: opt_str(it, "source").unwrap_or_else(|| "custom".into()),
                            installed: it.get("installed").and_then(Value::as_bool).unwrap_or(false),
                            enabled: it.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                            via: opt_str(it, "via"),
                            bin_path: opt_str(it, "bin_path"),
                            missing: it.get("missing").and_then(Value::as_str).unwrap_or("").to_string(),
                            login: it.get("login").and_then(Value::as_str).unwrap_or("").to_string(),
                            is_default: it.get("is_default").and_then(Value::as_bool).unwrap_or(false),
                            version: opt_str(it, "version"),
                            description: opt_str(it, "description"),
                            can_install: it.get("can_install").and_then(Value::as_bool).unwrap_or(false),
                            has_sha256: it.get("has_sha256").and_then(Value::as_bool).unwrap_or(false),
                            custom,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Self {
            default_backend: opt_str(v, "default_backend"),
            path_ready: v.get("path_ready").and_then(Value::as_bool).unwrap_or(false),
            registry_cached_at: v.get("registry_cached_at").and_then(Value::as_u64),
            max_backends: v.get("max_backends").and_then(Value::as_u64).unwrap_or(32),
            active_count: v.get("active_count").and_then(Value::as_u64).unwrap_or(0),
            items,
        }
    }

    pub fn find(&self, id: &str) -> Option<&AgentItem> {
        self.items.iter().find(|it| it.id == id)
    }
}

/// 添加 / 编辑自定义代理的表单状态。
#[derive(Debug, Clone, Default)]
pub struct CustomForm {
    pub editing: bool,
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: String,
    pub extra_args: String,
    pub env_text: String,
    pub existing_env_keys: Vec<String>,
    pub err: String,
    pub busy: bool,
    pub seq: i64,
}

/// 「代理管理」面板运行态（单份由 `Ws` 持有，供 `SLOT_AGENTS` 视图渲染）。
#[derive(Debug, Clone, Default)]
pub struct AgentMgrState {
    pub loaded: bool,
    pub loading: bool,
    pub refreshing: bool,
    pub installing: BTreeSet<String>,
    pub configuring: bool,
    pub registry_expanded: bool,
    pub snap: CatalogSnap,
    pub notice: String,
    pub err: String,
    pub form: Option<CustomForm>,
    pub form_seq: i64,
}

impl AgentMgrState {
    pub fn open_add_form(&mut self) {
        self.form_seq += 1;
        self.form = Some(CustomForm {
            editing: false,
            seq: self.form_seq,
            ..CustomForm::default()
        });
        self.err.clear();
    }

    pub fn open_edit_form(&mut self, id: &str) {
        let Some(item) = self.snap.find(id) else {
            return;
        };
        let (name, command, args, extra_args, existing_env_keys) = match &item.custom {
            Some(c) => (
                c.name.clone().unwrap_or_else(|| item.title.clone()),
                c.command.clone().or_else(|| item.bin_path.clone()).unwrap_or_default(),
                join_args(&c.args),
                join_args(&c.extra_args),
                c.env_keys.clone(),
            ),
            None => (
                item.title.clone(),
                item.bin_path.clone().unwrap_or_default(),
                String::new(),
                String::new(),
                Vec::new(),
            ),
        };
        self.form_seq += 1;
        self.form = Some(CustomForm {
            editing: true,
            id: item.id.clone(),
            name,
            command,
            args,
            extra_args,
            env_text: String::new(),
            existing_env_keys,
            err: String::new(),
            busy: false,
            seq: self.form_seq,
        });
        self.err.clear();
    }
}

/// 判断代理标识是否合法（与 `finyard_acp::registry::id_ok` 保持一致）。
pub fn agent_id_ok(s: &str) -> bool {
    short_ok(s) && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

/// 判断环境变量名是否属于禁止覆盖的安全黑名单（与 `finyard-acp` 一致）。
pub fn forbidden_env_key(k: &str) -> bool {
    k == "PATH" || k.starts_with("LD_") || k.starts_with("DYLD_") || k.starts_with("FINYARD_") || k.starts_with("ORCA_") || k == "CLAUDECODE"
}

/// 将单行命令行参数按空白与引号拆分为参数数组（支持单引号与双引号）。
pub fn parse_args_line(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if q == '"' && ch == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                } else {
                    return Err("参数末尾出现孤立的反斜杠转义".into());
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                in_token = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_token = true;
                } else {
                    return Err("参数末尾出现孤立的反斜杠转义".into());
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            c if c.is_control() => return Err("参数里不能包含控制字符".into()),
            c => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("参数引号未闭合，请检查引号配对".into());
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'') {
                let escaped = a.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 解析多行 `KEY=VALUE` 环境变量文本；忽略空行与 `#` 注释行，拦截非法键名与安全黑名单。
pub fn parse_env_lines(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            return Err(format!("环境变量第 {} 行缺少「=」，请写成 KEY=VALUE", idx + 1));
        };
        let key = k.trim();
        if key.is_empty() || key.contains('=') || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(format!("环境变量第 {} 行的键名「{key}」不合规矩", idx + 1));
        }
        if forbidden_env_key(key) {
            return Err(format!("出于安全限制，不允许设置环境变量 {key}"));
        }
        if v.contains('\0') {
            return Err(format!("环境变量 {key} 的值不能包含空字节"));
        }
        env.insert(key.to_string(), v.to_string());
    }
    Ok(env)
}

/// 校验自定义代理表单并构造发往 `finyard.acp` `configure_backend(upsert_custom)` 的参数对象。
#[allow(clippy::too_many_arguments)]
pub fn build_upsert_args(
    editing: bool,
    id_raw: &str,
    name_raw: &str,
    cmd_raw: &str,
    args_raw: &str,
    extra_args_raw: &str,
    env_raw: &str,
    existing_env_keys: &[String],
) -> Result<Value, String> {
    let id = id_raw.trim();
    if id.is_empty() {
        return Err("请填写代理标识（id），仅支持小写字母、数字、. - _".into());
    }
    if !agent_id_ok(id) {
        return Err(format!("代理标识「{id}」不合规矩：须以小写字母或数字开头，仅含小写字母、数字、. - _"));
    }
    let cmd = cmd_raw.trim();
    if cmd.is_empty() {
        return Err("请填写可执行文件（command），可以是绝对路径或 PATH 中的命令名".into());
    }
    if cmd.chars().any(char::is_control) {
        return Err("可执行文件路径不能包含控制字符".into());
    }
    if cmd.contains('/') && !cmd.starts_with('/') && !cmd.starts_with("~/") {
        return Err("可执行文件（command）要么只写命令名（在 PATH 中查找），要么写完整绝对路径（以 / 或 ~/ 开头）".into());
    }
    let args = parse_args_line(args_raw)?;
    let extra_args = parse_args_line(extra_args_raw)?;
    let env_map = parse_env_lines(env_raw)?;

    let mut obj = Map::new();
    obj.insert("op".into(), "upsert_custom".into());
    obj.insert("id".into(), id.into());
    obj.insert("enabled".into(), true.into());
    let name = name_raw.trim();
    if !name.is_empty() {
        obj.insert("name".into(), name.into());
    }
    obj.insert("command".into(), cmd.into());
    if !args.is_empty() {
        obj.insert("args".into(), json!(args));
    }
    if !extra_args.is_empty() {
        obj.insert("extra_args".into(), json!(extra_args));
    }
    if !env_map.is_empty() {
        obj.insert("env".into(), json!(env_map));
    } else if editing && !existing_env_keys.is_empty() {
        obj.insert("preserve_env".into(), true.into());
    }
    Ok(Value::Object(obj))
}

fn format_cache_time(cached_at: Option<u64>) -> String {
    match cached_at {
        Some(secs) if secs > 0 => format!("已缓存（{}）", clock(secs.saturating_mul(1000))),
        _ => "尚未拉取（离线默认不联网）".into(),
    }
}

fn act(name: &str, args: Value) -> Value {
    json!({ "name": name, "args": args })
}

fn btn(key: &str, text: &str, tone: &str, enabled: bool, action: Value) -> Value {
    json!({
        "type": "button",
        "key": key,
        "text": text,
        "tone": tone,
        "enabled": enabled,
        "action": action,
    })
}

/// 渲染「代理管理」完整声明式页面（4 个平等透明分组 + 顶栏状态与动作 + 自定义编辑表单）。
pub fn agents_page(st: &AgentMgrState, acp_up: bool, fleet_banner: &str) -> Value {
    let busy = st.refreshing || st.configuring;
    let default_badge = match &st.snap.default_backend {
        Some(def) => format!("默认: {def}"),
        None => "未设默认代理".into(),
    };

    let mut header_btns = vec![
        btn(
            "ag/refresh-local",
            if st.refreshing { "探测中…" } else { "重新探测本机" },
            "plain",
            acp_up && !busy,
            act("ag-refresh-local", json!([])),
        ),
        btn(
            "ag/refresh-reg",
            if st.refreshing { "刷新中…" } else { "刷新官方注册表" },
            "plain",
            acp_up && !busy,
            act("ag-refresh-registry", json!([])),
        ),
        btn(
            "ag/add-custom",
            "+ 添加自定义代理",
            "primary",
            acp_up && !st.configuring,
            act("ag-form-open", json!([])),
        ),
    ];
    if !acp_up {
        header_btns.push(btn("ag/goto-plugins", "去设置检查插件", "plain", true, act("ag-goto-plugins", json!([]))));
    }

    let mut kids = vec![json!({
        "type": "header",
        "key": "ag/header",
        "text": "代理管理",
        "badge": default_badge,
        "label": "代理管理:标题",
        "children": header_btns,
    })];

    let path_label = if !acp_up {
        "代理底座未运行"
    } else if st.snap.path_ready {
        "登录 PATH 已就绪"
    } else if st.loaded {
        "正在探测登录 PATH…"
    } else {
        "正在加载目录…"
    };
    let status_summary = format!(
        "活跃后端 {}/{} · {} · 官方注册表：{} · 所有外部代理三源平等接入，零一等公民",
        st.snap.active_count,
        st.snap.max_backends,
        path_label,
        format_cache_time(st.snap.registry_cached_at),
    );
    kids.push(json!({
        "type": "text",
        "key": "ag/summary",
        "style": "small",
        "shade": "dim",
        "label": "代理管理:状态摘要",
        "text": status_summary,
    }));

    if !acp_up {
        let msg = if fleet_banner.is_empty() {
            "finyard.acp 代理底座当前未运行，请前往「设置 → 插件管理」检查状态。"
        } else {
            fleet_banner
        };
        kids.push(json!({
            "type": "banner",
            "key": "ag/acp-down",
            "tone": "alert",
            "text": msg,
        }));
    } else if st.loaded && st.snap.default_backend.is_none() {
        kids.push(json!({
            "type": "banner",
            "key": "ag/no-default",
            "tone": "call",
            "text": "尚未设置默认代理。请在下方本机已探测、官方 ACP 注册表、本地自定义或底部内置兜底 freehand 中显式选择一项设为默认（绝不自动拿首项冒充）。",
        }));
    }

    if !st.err.is_empty() {
        kids.push(json!({
            "type": "banner",
            "key": "ag/err",
            "tone": "alert",
            "text": st.err,
        }));
    } else if !st.notice.is_empty() {
        kids.push(json!({
            "type": "banner",
            "key": "ag/notice",
            "tone": "plain",
            "text": st.notice,
        }));
    }

    kids.push(json!({ "type": "divider", "key": "ag/div-top" }));

    // 主列表区域（可滚动）
    let mut list_kids: Vec<Value> = Vec::new();

    if let Some(f) = &st.form {
        list_kids.push(render_custom_form(f));
    }

    // 四个平等透明的分组：1. 本机已探测（仅列本机实际命中的可执行项）；2. 官方 ACP 注册表；3. 本地自定义；4. 内置可选兜底（固定置底）
    let path_items: Vec<&AgentItem> = st.snap.items.iter().filter(|it| it.source == "path_detected" && it.installed).collect();
    let mut reg_installed: Vec<&AgentItem> = st.snap.items.iter().filter(|it| it.source == "registry" && it.installed).collect();
    let reg_uninstalled: Vec<&AgentItem> = st.snap.items.iter().filter(|it| it.source == "registry" && !it.installed).collect();
    let custom_items: Vec<&AgentItem> = st.snap.items.iter().filter(|it| it.source == "custom").collect();
    let fallback_items: Vec<&AgentItem> = st.snap.items.iter().filter(|it| it.source == "builtin_fallback").collect();

    // 分组 1：本机已探测
    list_kids.push(json!({
        "type": "group",
        "key": "ag/grp-path",
        "text": "本机已探测（登录 shell PATH）",
        "count": path_items.len().to_string(),
        "tone": "plain",
    }));
    if path_items.is_empty() {
        list_kids.push(json!({
            "type": "text",
            "key": "ag/path-empty",
            "style": "small",
            "shade": "faint",
            "text": "未在登录 shell PATH 中探测到外部 ACP CLI；可点「重新探测本机」、从官方注册表安装或添加本地自定义代理。",
        }));
    } else {
        for it in path_items {
            list_kids.push(render_path_item(it, acp_up && !st.configuring));
        }
    }

    // 分组 2：官方 ACP 注册表
    let reg_total = reg_installed.len() + reg_uninstalled.len();
    list_kids.push(json!({
        "type": "group",
        "key": "ag/grp-reg",
        "text": "官方 ACP 注册表（按需刷新与校验安装）",
        "count": reg_total.to_string(),
        "tone": "plain",
    }));
    if reg_total == 0 {
        list_kids.push(json!({
            "type": "text",
            "key": "ag/reg-empty",
            "style": "small",
            "shade": "faint",
            "text": "尚未拉取官方 ACP 注册表缓存（默认不自动联网）。点上方「刷新官方注册表」即可按需获取并安装。",
        }));
    } else {
        for it in reg_installed.drain(..) {
            list_kids.push(render_registry_item(it, acp_up && !st.configuring, st.installing.contains(&it.id)));
        }
        let limit = if st.registry_expanded {
            reg_uninstalled.len().min(60)
        } else {
            REGISTRY_FOLD_LIMIT
        };
        for it in reg_uninstalled.iter().take(limit) {
            list_kids.push(render_registry_item(it, acp_up && !st.configuring, st.installing.contains(&it.id)));
        }
        if reg_uninstalled.len() > limit {
            let left = reg_uninstalled.len() - limit;
            list_kids.push(json!({
                "type": "toolbar",
                "key": "ag/reg-more-bar",
                "children": [
                    btn(
                        "ag/reg-more",
                        &format!("展开更多注册表项（还有 {left} 项）"),
                        "plain",
                        true,
                        act("ag-reg-expand", json!([!st.registry_expanded])),
                    )
                ]
            }));
        }
    }

    // 分组 3：本地自定义（agents.json）
    list_kids.push(json!({
        "type": "group",
        "key": "ag/grp-custom",
        "text": "本地自定义（agents.json）",
        "count": custom_items.len().to_string(),
        "tone": "plain",
    }));
    if custom_items.is_empty() {
        list_kids.push(json!({
            "type": "text",
            "key": "ag/custom-empty",
            "style": "small",
            "shade": "faint",
            "text": "暂无本地自定义代理。点上方「+ 添加自定义代理」即可写入 agents.json 并即时热生效。",
        }));
    } else {
        for it in custom_items {
            list_kids.push(render_custom_item(it, acp_up && !st.configuring));
        }
    }

    // 分组 4：内置可选兜底（固定置底，绝不抢占默认位）
    list_kids.push(json!({
        "type": "group",
        "key": "ag/grp-fallback",
        "text": "内置可选兜底（固定置底，不抢占默认位）",
        "count": fallback_items.len().to_string(),
        "tone": "plain",
    }));
    if fallback_items.is_empty() {
        list_kids.push(json!({
            "type": "text",
            "key": "ag/fallback-loading",
            "style": "small",
            "shade": "faint",
            "text": "正在读取内置兜底 freehand 状态…",
        }));
    } else {
        for it in fallback_items {
            list_kids.push(render_fallback_item(it, acp_up && !st.configuring));
        }
    }

    kids.push(json!({
        "type": "list",
        "key": "ag/list",
        "label": "代理管理:目录列表",
        "children": list_kids,
    }));

    json!({
        "type": "page",
        "key": "ag/page",
        "children": kids,
    })
}

fn default_and_enable_buttons(it: &AgentItem, can_act: bool, prefix: &str) -> Vec<Value> {
    let mut acts = Vec::new();
    if it.is_default {
        acts.push(btn(
            &format!("{prefix}/undefault"),
            "取消默认",
            "plain",
            can_act,
            act("ag-set-default", json!([Value::Null])),
        ));
    } else if it.enabled && it.installed {
        acts.push(btn(
            &format!("{prefix}/default"),
            "设为默认",
            "primary",
            can_act,
            act("ag-set-default", json!([it.id])),
        ));
    }
    acts.push(btn(
        &format!("{prefix}/toggle"),
        if it.enabled { "停用" } else { "启用" },
        "plain",
        can_act,
        act("ag-set-enabled", json!([it.id, !it.enabled])),
    ));
    acts
}

fn status_tag(it: &AgentItem) -> String {
    if it.is_default {
        format!("{} · 当前默认", it.id)
    } else if !it.installed {
        format!("{} · 未安装", it.id)
    } else if !it.enabled {
        format!("{} · 已停用", it.id)
    } else {
        it.id.clone()
    }
}

fn render_path_item(it: &AgentItem, can_act: bool) -> Value {
    let prefix = format!("ag/path/{}", it.id);
    let mut bar_kids = Vec::new();
    if let Some(bin) = &it.bin_path {
        bar_kids.push(json!({
            "type": "text",
            "key": format!("{prefix}/bin"),
            "style": "code",
            "lines": 1,
            "text": bin,
        }));
    }
    bar_kids.push(json!({ "type": "spacer" }));
    bar_kids.extend(default_and_enable_buttons(it, can_act, &prefix));
    json!({
        "type": "card",
        "key": prefix,
        "text": it.title,
        "value": status_tag(it),
        "since": "本机 PATH",
        "tone": if it.is_default { "call" } else { "plain" },
        "children": [{
            "type": "toolbar",
            "key": format!("{prefix}/acts"),
            "children": bar_kids,
        }],
    })
}

fn render_registry_item(it: &AgentItem, can_act: bool, installing: bool) -> Value {
    let prefix = format!("ag/reg/{}", it.id);
    let mut meta_parts = Vec::new();
    if let Some(ver) = &it.version {
        meta_parts.push(format!("v{ver}"));
    }
    if it.installed {
        meta_parts.push("已安装".into());
    } else if it.can_install {
        meta_parts.push(if it.has_sha256 {
            "SHA-256 校验安装".into()
        } else {
            "无 SHA-256（安装前需确认）".into()
        });
    } else {
        meta_parts.push("无当前平台预编译包".into());
    }
    if let Some(desc) = &it.description {
        meta_parts.push(desc.clone());
    }
    let mut bar_kids = Vec::new();
    if !meta_parts.is_empty() {
        bar_kids.push(json!({
            "type": "text",
            "key": format!("{prefix}/desc"),
            "style": "small",
            "shade": "dim",
            "lines": 1,
            "text": meta_parts.join(" · "),
        }));
    }
    bar_kids.push(json!({ "type": "spacer" }));
    if it.installed {
        bar_kids.extend(default_and_enable_buttons(it, can_act, &prefix));
    } else if it.can_install {
        bar_kids.push(btn(
            &format!("{prefix}/install"),
            if installing { "安装中…" } else { "安装" },
            "primary",
            can_act && !installing,
            act("ag-install", json!([it.id, it.has_sha256])),
        ));
    }
    let mut card_kids = vec![json!({
        "type": "toolbar",
        "key": format!("{prefix}/acts"),
        "children": bar_kids,
    })];
    if let Some(bin) = &it.bin_path {
        card_kids.push(json!({
            "type": "text",
            "key": format!("{prefix}/bin"),
            "style": "code",
            "lines": 1,
            "text": bin,
        }));
    }
    json!({
        "type": "card",
        "key": prefix,
        "text": it.title,
        "value": status_tag(it),
        "since": if it.installed { "官方注册表 · 已装" } else { "官方注册表" },
        "tone": if it.is_default { "call" } else { "plain" },
        "children": card_kids,
    })
}

fn render_custom_item(it: &AgentItem, can_act: bool) -> Value {
    let prefix = format!("ag/custom/{}", it.id);
    let cmd_line = match &it.custom {
        Some(c) => {
            let mut parts = Vec::new();
            if let Some(cmd) = c.command.as_deref().or(it.bin_path.as_deref()) {
                parts.push(cmd.to_string());
            }
            if !c.args.is_empty() {
                parts.push(join_args(&c.args));
            }
            if !c.extra_args.is_empty() {
                parts.push(format!("(+ {})", join_args(&c.extra_args)));
            }
            parts.join(" ")
        }
        None => it.bin_path.clone().unwrap_or_default(),
    };
    let mut bar_kids = Vec::new();
    if !cmd_line.is_empty() {
        bar_kids.push(json!({
            "type": "text",
            "key": format!("{prefix}/cmd"),
            "style": "code",
            "lines": 1,
            "text": cmd_line,
        }));
    }
    bar_kids.push(json!({ "type": "spacer" }));
    bar_kids.extend(default_and_enable_buttons(it, can_act, &prefix));
    bar_kids.push(btn(&format!("{prefix}/edit"), "编辑", "plain", can_act, act("ag-form-edit", json!([it.id]))));
    bar_kids.push(btn(
        &format!("{prefix}/remove"),
        "删除",
        "alert",
        can_act,
        act("ag-remove-custom", json!([it.id])),
    ));
    let mut card_kids = vec![json!({
        "type": "toolbar",
        "key": format!("{prefix}/acts"),
        "children": bar_kids,
    })];
    if let Some(c) = &it.custom
        && !c.env_keys.is_empty()
    {
        // 安全红线：仅展示环境变量键名，绝不暴露密钥值
        card_kids.push(json!({
            "type": "text",
            "key": format!("{prefix}/env"),
            "style": "small",
            "shade": "dim",
            "lines": 1,
            "text": format!("环境变量键（值已隐藏）：{}", c.env_keys.join(", ")),
        }));
    }
    json!({
        "type": "card",
        "key": prefix,
        "text": it.title,
        "value": status_tag(it),
        "since": "agents.json",
        "tone": if it.is_default { "call" } else { "plain" },
        "children": card_kids,
    })
}

fn render_fallback_item(it: &AgentItem, can_act: bool) -> Value {
    let prefix = format!("ag/fallback/{}", it.id);
    let mut bar_kids = vec![
        json!({
            "type": "text",
            "key": format!("{prefix}/desc"),
            "style": "small",
            "shade": "dim",
            "lines": 1,
            "text": "纯 Rust 内置可选兜底（不抢占默认位）；零外部依赖，可按需启停或显式设为默认。",
        }),
        json!({ "type": "spacer" }),
    ];
    bar_kids.extend(default_and_enable_buttons(it, can_act, &prefix));
    json!({
        "type": "card",
        "key": prefix,
        "text": it.title,
        "value": if it.is_default {
            "纯 Rust 内置可选兜底 · 当前默认"
        } else if !it.enabled {
            "纯 Rust 内置可选兜底 · 已停用"
        } else {
            "纯 Rust 内置可选兜底（不抢占默认位）"
        },
        "since": "置底兜底",
        "tone": if it.is_default { "call" } else { "plain" },
        "children": [{
            "type": "toolbar",
            "key": format!("{prefix}/acts"),
            "children": bar_kids,
        }],
    })
}

fn render_custom_form(f: &CustomForm) -> Value {
    let submit = act(
        "ag-form-submit",
        json!([
            { "input": "ag_id" },
            { "input": "ag_name" },
            { "input": "ag_cmd" },
            { "input": "ag_args" },
            { "input": "ag_extra" },
            { "input": "ag_env" },
        ]),
    );
    let title = if f.editing {
        format!("编辑自定义代理：{}", f.id)
    } else {
        "添加自定义代理（写入 agents.json 并即时热重载）".into()
    };
    let env_hint = if f.editing && !f.existing_env_keys.is_empty() {
        format!(
            "环境变量（每行 KEY=VALUE；已有键：{}，值已隐藏，留空保留原值，填写则覆盖）",
            f.existing_env_keys.join(", ")
        )
    } else {
        "环境变量（可选，每行 KEY=VALUE；禁止 PATH / LD_* / DYLD_* / FINYARD_* / ORCA_*）".into()
    };
    let mut kids = vec![
        json!({ "type": "text", "key": "agf/lbl-id", "style": "small", "shade": "dim", "text": "代理标识（id，必填）" }),
        json!({
            "type": "input",
            "key": "ag_id",
            "placeholder": "例如 my-acp（小写字母、数字、. - _）",
            "value": f.id,
            "seq": f.seq,
            "focus": !f.editing,
            "enabled": !f.editing && !f.busy,
            "label": "自定义代理:标识",
        }),
        json!({ "type": "text", "key": "agf/lbl-name", "style": "small", "shade": "dim", "text": "显示名称（name，可选）" }),
        json!({
            "type": "input",
            "key": "ag_name",
            "placeholder": "例如 My ACP Agent",
            "value": f.name,
            "seq": f.seq,
            "focus": f.editing,
            "enabled": !f.busy,
            "label": "自定义代理:名称",
        }),
        json!({ "type": "text", "key": "agf/lbl-cmd", "style": "small", "shade": "dim", "text": "可执行文件（command，必填）" }),
        json!({
            "type": "input",
            "key": "ag_cmd",
            "placeholder": "完整路径 /usr/local/bin/my-acp 或 PATH 中的命令名",
            "value": f.command,
            "seq": f.seq,
            "enabled": !f.busy,
            "label": "自定义代理:命令",
        }),
        json!({ "type": "text", "key": "agf/lbl-args", "style": "small", "shade": "dim", "text": "启动参数（args，可选，空格分隔）" }),
        json!({
            "type": "input",
            "key": "ag_args",
            "placeholder": "例如 acp --stdio",
            "value": f.args,
            "seq": f.seq,
            "enabled": !f.busy,
            "label": "自定义代理:参数",
        }),
        json!({ "type": "text", "key": "agf/lbl-extra", "style": "small", "shade": "dim", "text": "追加参数（extra_args，可选，空格分隔）" }),
        json!({
            "type": "input",
            "key": "ag_extra",
            "placeholder": "附加在参数末尾的额外选项",
            "value": f.extra_args,
            "seq": f.seq,
            "enabled": !f.busy,
            "label": "自定义代理:追加参数",
        }),
        json!({ "type": "text", "key": "agf/lbl-env", "style": "small", "shade": "dim", "text": env_hint }),
        json!({
            "type": "input",
            "key": "ag_env",
            "multiline": true,
            "placeholder": "API_KEY=...\nBASE_URL=...",
            "value": f.env_text,
            "seq": f.seq,
            "enabled": !f.busy,
            "label": "自定义代理:环境变量",
        }),
    ];
    if !f.err.is_empty() {
        kids.push(json!({
            "type": "banner",
            "key": "agf/err",
            "tone": "alert",
            "text": f.err,
        }));
    }
    kids.push(json!({
        "type": "toolbar",
        "key": "agf/acts",
        "children": [
            btn("agf/save", if f.busy { "保存中…" } else { "保存" }, "primary", !f.busy, submit),
            btn("agf/cancel", "取消", "plain", !f.busy, act("ag-form-close", json!([]))),
        ],
    }));
    json!({
        "type": "card",
        "key": "ag/form",
        "text": title,
        "tone": "call",
        "children": kids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use finyard_plugin::decl;

    #[test]
    fn parse_args_and_env_reject_invalid_and_blacklisted() {
        assert_eq!(
            parse_args_line("acp --dir \"/tmp/my dir\" 'arg two'").unwrap(),
            vec!["acp", "--dir", "/tmp/my dir", "arg two"]
        );
        assert!(parse_args_line("--bad \"unterminated").is_err());

        let env = parse_env_lines("# comment\nAPI_KEY=abc=123\n\nREGION=us").unwrap();
        assert_eq!(env.get("API_KEY").map(String::as_str), Some("abc=123"));
        assert_eq!(env.get("REGION").map(String::as_str), Some("us"));

        for bad in [
            "PATH=/tmp",
            "DYLD_INSERT_LIBRARIES=/x",
            "LD_PRELOAD=/x",
            "FINYARD_HOME=/x",
            "ORCA_TOKEN=1",
            "CLAUDECODE=1",
        ] {
            let err = parse_env_lines(bad).unwrap_err();
            assert!(err.contains("不允许设置环境变量"), "{bad} -> {err}");
        }
        assert!(parse_env_lines("NO_EQUALS_HERE").is_err());
    }

    #[test]
    fn build_upsert_args_validates_command_and_preserves_env_on_edit() {
        assert!(build_upsert_args(false, "bad/id", "", "bin", "", "", "", &[]).is_err());
        assert!(build_upsert_args(false, "my-acp", "", "./rel/bin", "", "", "", &[]).is_err());

        let add = build_upsert_args(false, "my-acp", "My ACP", "/usr/local/bin/my-acp", "acp --stdio", "", "TOKEN=xyz", &[]).unwrap();
        assert_eq!(add["op"], "upsert_custom");
        assert_eq!(add["id"], "my-acp");
        assert_eq!(add["args"], json!(["acp", "--stdio"]));
        assert_eq!(add["env"]["TOKEN"], "xyz");

        let edit_keep = build_upsert_args(true, "my-acp", "My ACP 2", "/usr/local/bin/my-acp", "acp", "", "", &["TOKEN".into()]).unwrap();
        assert_eq!(edit_keep["preserve_env"], true);
        assert!(edit_keep.get("env").is_none());
    }

    #[test]
    fn agents_page_renders_four_groups_with_freehand_last_and_hides_secret_values() {
        let cat = CatalogSnap::from_value(&json!({
            "default_backend": null,
            "path_ready": true,
            "registry_cached_at": 1766979000u64,
            "max_backends": 32,
            "active_count": 3,
            "items": [
                {
                    "id": "pi-acp",
                    "title": "Pi",
                    "source": "path_detected",
                    "installed": true,
                    "enabled": true,
                    "bin_path": "/usr/local/bin/pi-acp",
                    "is_default": false,
                    "can_install": false,
                    "has_sha256": false
                },
                {
                    "id": "codex-acp",
                    "title": "Codex",
                    "source": "registry",
                    "installed": false,
                    "enabled": false,
                    "version": "1.2.0",
                    "description": "Official registry agent",
                    "can_install": true,
                    "has_sha256": false
                },
                {
                    "id": "my-acp",
                    "title": "My Custom",
                    "source": "custom",
                    "installed": true,
                    "enabled": true,
                    "bin_path": "/opt/my-acp",
                    "is_default": false,
                    "custom": {
                        "enabled": true,
                        "command": "/opt/my-acp",
                        "args": ["acp"],
                        "extra_args": [],
                        "env_keys": ["SECRET_API_KEY"]
                    }
                },
                {
                    "id": "freehand",
                    "title": "freehand",
                    "source": "builtin_fallback",
                    "installed": true,
                    "enabled": true,
                    "is_default": false
                }
            ]
        }));
        let mut st = AgentMgrState {
            loaded: true,
            snap: cat,
            ..AgentMgrState::default()
        };
        st.open_add_form();

        let tree = agents_page(&st, true, "");
        let (_node, problems) = decl::parse(&tree).expect("声明式树解析必须通过");
        assert!(problems.is_empty(), "声明式树不应有任何问题：{problems:?}");

        let text = tree.to_string();
        assert!(text.contains("尚未设置默认代理"));
        assert!(text.contains("本机已探测"));
        assert!(text.contains("官方 ACP 注册表"));
        assert!(text.contains("本地自定义"));
        assert!(text.contains("内置可选兜底"));
        assert!(text.contains("SECRET_API_KEY"));
        assert!(text.contains("值已隐藏"));
        // 确认 freehand 分组位于末尾
        let pos_custom = text.find("ag/grp-custom").unwrap();
        let pos_fallback = text.find("ag/grp-fallback").unwrap();
        assert!(pos_fallback > pos_custom, "内置兜底 freehand 必须固定置底");
    }
}
