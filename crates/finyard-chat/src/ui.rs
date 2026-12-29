//! 一个视图画成什么样：声明式的树（`docs/decl-ui.md`）。
//! 对话的行不在树里：树里只有消息流的名字 [`LINES`]，行走 `list` 消息（`finyard_chat::Screen`）。
//! 会变多变少的一排一排都写 `key`：上面多一排，输入框不能跟着重造。
use finyard_plugin::serde_json::{Value, json};

/// 消息流的 key。
pub const LINES: &str = "lines";
/// 输入框的 key。几个对话共用一个：切走再回来，打了一半的字还在。
pub const SAY: &str = "say";

fn act(name: &str, args: Value) -> Value {
    json!({"name": name, "args": args})
}

fn button(label: &str, text: &str, action: Value) -> Value {
    json!({"type": "button", "key": label, "label": label, "text": text, "action": action})
}

fn bar(key: &str, kids: Vec<Value>) -> Value {
    json!({"type": "toolbar", "key": key, "children": kids})
}

fn small(label: &str, text: &str, shade: &str) -> Value {
    json!({"type": "text", "style": "small", "shade": shade, "label": label, "text": text})
}

fn page(banner: &str, kids: Vec<Value>) -> Value {
    let mut all = vec![];
    if !banner.is_empty() {
        all.push(json!({"type": "banner", "key": "banner", "label": "对话:横幅", "text": banner}));
    }
    all.extend(kids);
    json!({"type": "page", "children": all})
}

/// 会话列表。
pub struct List {
    pub count: String,
    pub today: String,
    /// 这一屏前面还有
    pub top: bool,
    /// 往下还有
    pub more: bool,
    /// 换了一屏就加一：从头看起
    pub seq: i64,
    pub rows: Vec<Value>,
}

impl List {
    pub fn page(self, banner: &str) -> Value {
        let mut kids = vec![bar(
            "head",
            vec![
                small("", "会话", "dim"),
                small("会话:数", &self.count, "faint"),
                json!({"type": "spacer"}),
                button("新对话", "新对话", act("new-conv", json!([]))),
            ],
        )];
        if self.top {
            kids.push(bar("top", vec![button("会话:回到最前面", "回到最前面", act("to-top", json!([])))]));
        }
        let mut list = json!({"type": "list", "key": "sessions", "label": "会话:列表", "seq": self.seq, "children": self.rows});
        if self.more {
            list["more"] = act("load-more", json!([]));
        }
        kids.push(list);
        kids.push(json!({"type": "group", "text": "今天"}));
        kids.push(json!({"type": "text", "style": "strong", "label": "会话:今天", "text": self.today}));
        page(banner, kids)
    }
}

/// 新对话：选文件夹。
pub fn folders(banner: &str, list: &[String]) -> Value {
    let mut kids = vec![bar(
        "head",
        vec![
            button("‹ 会话", "‹ 会话", act("back", json!([]))),
            json!({"type": "text", "style": "strong", "label": "对话:选文件夹", "text": "新对话：在哪个文件夹里干？"}),
        ],
    )];
    if !list.is_empty() {
        kids.push(json!({"type": "group", "text": "最近用过的"}));
    }
    kids.extend(
        list.iter()
            .map(|f| json!({"type": "row", "key": format!("f/{f}"), "text": f, "action": act("folder", json!([f]))})),
    );
    kids.push(bar("other", vec![button("选别的文件夹…", "选别的文件夹…", act("other-folder", json!([])))]));
    page(banner, kids)
}

/// 能选的一样东西：模型、代理、工作区、空闲多久停。
pub struct Pick {
    pub value: String,
    pub name: String,
    pub desc: String,
    pub cur: bool,
}

/// 对话顶上能点开的一个小条。`kind` 是点它时回给插件的号。
pub struct Chip {
    pub kind: i64,
    pub label: &'static str,
    pub text: String,
    pub open: bool,
}

/// 工作台模式尚未打开具体会话时的引导空态数据。
pub struct WorkbenchWelcome<'a> {
    pub workspace_title: Option<String>,
    pub cwd: Option<&'a str>,
    pub default_agent: Option<String>,
    pub has_any_agent: bool,
}

/// 工作台模式干净主舞台引导空态（彻底取代旧式会话列表首屏）。
pub fn workbench_welcome(banner: &str, w: &WorkbenchWelcome) -> Value {
    let mut kids = Vec::new();
    let title = match &w.workspace_title {
        Some(t) => format!("当前工作区：{t}"),
        None => "工作区对话".to_string(),
    };
    kids.push(json!({
        "type": "text",
        "key": "wb/title",
        "style": "title",
        "label": "工作台:标题",
        "text": title,
    }));
    if let Some(cwd) = w.cwd.filter(|s| !s.is_empty()) {
        kids.push(json!({
            "type": "text",
            "key": "wb/cwd",
            "style": "code",
            "shade": "dim",
            "label": "工作台:路径",
            "text": cwd,
        }));
    }
    let guide_text = if w.cwd.is_some() {
        "在当前工作区直接新开对话，或从左侧边栏点选已有会话继续；当前会话的权限审批与协作进展会直接内联在对话流中。"
    } else {
        "先在左侧边栏「登记仓库」并选择一个工作区，或点击工作区旁的「+ 对话」开始；右侧顶栏可随时展开同目录人机隔离终端。"
    };
    kids.push(json!({
        "type": "text",
        "key": "wb/guide",
        "style": "read",
        "shade": "dim",
        "label": "工作台:引导",
        "text": guide_text,
    }));

    if w.default_agent.is_none() {
        let msg = if w.has_any_agent {
            "尚未设置默认代理：请前往左下角「代理管理」选定默认代理，或在新建对话后手动选择可用代理。"
        } else {
            "尚未设置默认代理：请前往左下角「代理管理」探测/安装外部 ACP 代理，或启用内置兜底 freehand。"
        };
        kids.push(json!({
            "type": "banner",
            "key": "wb/no-default",
            "label": "工作台:未设默认代理",
            "text": msg,
        }));
    }

    let mut actions = Vec::new();
    if w.cwd.is_some() {
        let mut start_btn = button("工作台:在当前工作区新开对话", "在当前工作区新开对话", act("wb-new-conv", json!([])));
        start_btn["tone"] = json!("primary");
        actions.push(start_btn);
    }
    if w.default_agent.is_none() {
        actions.push(button("工作台:前往代理管理", "前往代理管理", act("wb-open-agents", json!([]))));
    }
    if !actions.is_empty() {
        kids.push(bar("wb/actions", actions));
    }
    page(banner, kids)
}

/// 一个对话，或者还没发第一句的新对话。
#[derive(Default)]
pub struct Conv {
    pub title: String,
    /// 工作台模式下隐藏旧式「‹ 回到会话列表」按钮
    pub hide_back: bool,
    /// 新对话还没有名字可改
    pub can_rename: bool,
    pub meta: String,
    /// `None`：这个提供方换不了模型
    pub model: Option<String>,
    pub bars: Value,
    pub chips: Vec<Chip>,
    pub models: Vec<Pick>,
    pub models_open: bool,
    pub picks: Vec<Pick>,
    pub older: bool,
    pub newer: bool,
    pub bottom_seq: i64,
    /// 排着的：号、开头的字
    pub queued: Vec<(Value, String)>,
    pub unsent: usize,
    /// 想放回输入框的一句：第几次、字
    pub offer: Option<(i64, String)>,
    pub running: bool,
    pub can_send: bool,
}

fn arrow(text: &str, open: bool) -> String {
    format!("{text} {}", if open { "▴" } else { "▾" })
}

/// 展开的一张选择卡片，同时最多一张。露 8 行，再多的在里面滚。
fn choices(label: &str, prefix: &str, event: &str, all: &[Pick]) -> Value {
    let one = |p: &Pick| {
        json!({"type": "choice", "key": format!("{event}/{}", p.value), "label": format!("{prefix}{}", p.name), "text": p.name, "note": p.desc,
            "selected": p.cur, "action": act(event, json!([p.value]))})
    };
    json!({"type": "list", "key": event, "label": label, "rows": all.len().clamp(1, 8), "children": all.iter().map(one).collect::<Vec<_>>()})
}

impl Conv {
    pub fn page(self, banner: &str) -> Value {
        let mut title = json!({"type": "text", "key": "title", "style": "title", "label": "对话:标题", "lines": 1, "text": self.title});
        if self.can_rename {
            title["edit"] = json!({"label": "对话:改名", "action": act("rename", json!([]))});
        }
        let mut meta = vec![small("对话:轮次", &self.meta, "dim")];
        if let Some(m) = &self.model {
            let mut link = small("对话:模型", &arrow(m, self.models_open), "dim");
            link["action"] = act("show-models", json!([]));
            meta.extend([small("", "·", "faint"), link]);
        }
        meta.extend([json!({"type": "spacer"}), json!({"type": "bars", "bars": self.bars})]);
        let mut head = Vec::new();
        if !self.hide_back {
            head.push(button("对话:回到会话列表", "‹", act("back", json!([]))));
        }
        head.push(title);
        let mut kids = vec![bar("head", head), bar("meta", meta), json!({"type": "divider"})];
        if !self.chips.is_empty() {
            let one = |c: &Chip| button(c.label, &arrow(&c.text, c.open), act("pick-open", json!([c.kind])));
            kids.push(bar("chips", self.chips.iter().map(one).collect()));
        }
        if self.models_open {
            kids.push(choices("对话:模型卡片", "模型:", "set-model", &self.models));
        } else if !self.picks.is_empty() {
            kids.push(choices("对话:选择卡片", "选:", "pick", &self.picks));
        }
        if self.older {
            kids.push(bar("older", vec![button("对话:更早的消息", "更早的消息", act("load-older", json!([])))]));
        }
        kids.push(json!({"type": "feed", "key": LINES, "label": "对话:列表", "seq": self.bottom_seq}));
        if self.newer {
            kids.push(bar("newer", vec![button("对话:回到最新", "有新消息，回到最新", act("newest", json!([])))]));
        }
        if !self.queued.is_empty() {
            let mut n = small("对话:排着", &format!("排着 {} 条", self.queued.len()), "dim");
            n["key"] = json!("queued");
            kids.push(n);
        }
        for (qid, preview) in &self.queued {
            let mut back = button("对话:撤回", "撤回", act("unqueue", json!([qid])));
            back["key"] = json!(format!("back/{qid}"));
            kids.push(bar(
                &format!("q/{qid}"),
                vec![
                    json!({"type": "text", "shade": "dim", "label": "对话:排着的话", "text": preview}),
                    json!({"type": "spacer"}),
                    back,
                ],
            ));
        }
        // 点了和输入框里的换过来：拿最早的那句，输入框里的排到最后，连着点能轮一遍
        if self.unsent > 0 {
            let text = match self.unsent {
                1 => "有一句没发出去，点了换回输入框".to_string(),
                n => format!("有 {n} 句没发出去，点了换回输入框"),
            };
            kids.push(bar("unsent", vec![button("对话:换回没发出去的", &text, act("swap", json!([{"take": SAY}])))]));
        }
        let send = act("send", json!([{"take": SAY}]));
        let mut say = json!({"type": "input", "key": SAY, "label": "对话:输入框", "placeholder": "说点什么，回车发送", "multiline": true,
            "focus": true, "enabled": self.can_send, "submit": send});
        if let Some((seq, text)) = self.offer {
            say["offer"] = json!({"seq": seq, "text": text, "action": act("took", json!([seq]))});
        }
        let mut foot = vec![say];
        if self.running {
            foot.push(button("对话:打断", "打断", act("stop", json!([]))));
        }
        let mut go = button("对话:发送", "发送", send);
        (go["tone"], go["enabled"]) = (json!("primary"), json!(self.can_send));
        foot.push(go);
        kids.push(bar("foot", foot));
        page(banner, kids)
    }
}
