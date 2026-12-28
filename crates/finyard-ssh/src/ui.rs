//! 主机列表界面，声明式的（`docs/decl-ui.md`）。平时是列表和四个按钮，点「加一台」「改」换成表单；
//! 登录的问答不在这里，写在终端里。多个视图共享同一份选中状态与表单。
use crate::St;
use crate::store::{AuthMethod, Host};
use finyard_plugin::proto::Level;
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{Answer, App, Ctx, Error};

#[derive(Default)]
pub struct Ui {
    sel: Option<String>,
    form: Option<Form>,
    /// 输入框换字用的号，用过的不再用
    seq: i32,
}

struct Form {
    /// 空的是新加
    id: String,
    auth: AuthMethod,
    /// 跳板的 id，空是直连
    jump: String,
    error: String,
    /// 打开时各栏的字；`key` 选了私钥文件就换掉
    was: Host,
    /// 换一个数，输入框才换成 `was` 里的字
    seq: i32,
    key_seq: i32,
}

fn since(ms: u64) -> String {
    if ms == 0 {
        return "没连过".into();
    }
    let ago = crate::now_ms().saturating_sub(ms) / 1000;
    match ago {
        0..60 => "刚连过".into(),
        60..3600 => format!("{} 分钟前", ago / 60),
        3600..86400 => format!("{} 小时前", ago / 3600),
        _ => format!("{} 天前", ago / 86400),
    }
}

fn act(name: &str, args: Value) -> Value {
    json!({"name": name, "args": args})
}

fn button(text: &str, name: &str, args: Value) -> Value {
    json!({"type": "button", "text": text, "action": act(name, args)})
}

fn small(text: &str) -> Value {
    json!({"type": "text", "text": text, "style": "small", "shade": "faint"})
}

/// 平时的样子：四个按钮、主机列表。
fn list(st: &St) -> Vec<Value> {
    let sel = st.ui.sel.as_deref().filter(|s| st.store.host(s).is_some());
    let picked = |text: &str, name: &str| json!({"type": "button", "text": text, "enabled": sel.is_some(), "action": {"name": name}});
    let mut add = button("加一台", "add", json!([]));
    add["tone"] = "primary".into();
    let mut kids = vec![json!({"type": "toolbar", "children": [
        add, button("导入", "import", json!([])), picked("改", "edit"), picked("删", "delete")
    ]})];
    // 主机列表坏了、写不了盘、导入的结果
    if let Some(note) = st.note.as_deref().filter(|n| !n.is_empty()) {
        kids.push(small(note));
    }
    let hosts = st.store.hosts();
    let rows: Vec<Value> = hosts
        .iter()
        .map(|h| {
            let n = st.shells(&h.id);
            json!({
                "type": "row",
                "key": format!("host:{}", h.id),
                "text": h.name,
                // 带端口：连到哪一眼看得出（便于直接分辨目标端口）
                "sub": h.target(),
                "since": if n > 0 { format!("开着 {n} 个") } else { since(h.last_unix_ms) },
                "status": if n > 0 { "run" } else { "stopped" },
                "selected": sel == Some(h.id.as_str()),
                "action": act("select", json!([h.id])),
            })
        })
        .collect();
    kids.push(json!({"type": "group", "text": "主机", "count": format!("{} 台", hosts.len())}));
    kids.push(json!({"type": "list", "key": "hosts", "label": "主机列表",
        "empty": "还没有主机。点「加一台」，或者「导入」。", "children": rows}));
    kids
}

/// 加一台、改一台的表单。字归主程序管，这里只在打开时（`seq` 变了）给一次；「保存」时一起带回来。
fn form(st: &St, f: &Form) -> Vec<Value> {
    let input = |key: &str, label: &str, hint: &str, value: &str| json!({"type": "input", "key": key, "label": label, "placeholder": hint, "value": value, "seq": f.seq});
    let auth = |text: &str, m: AuthMethod, i: i32| {
        let mut b = button(text, "auth", json!([i]));
        b["tone"] = if f.auth == m { "primary" } else { "plain" }.into();
        b
    };
    let jump = st.store.host(&f.jump).map_or("无（直连）".to_string(), |h| format!("经 {}", h.name));
    let mut kids = vec![
        json!({"type": "text", "text": if f.id.is_empty() { "加一台主机" } else { "改主机" }, "style": "strong"}),
        small("名字"),
        input("f-name", "名字", "空着就用「用户@地址」", &f.was.name),
        small("地址、端口"),
        json!({"type": "toolbar", "children": [
            input("f-host", "地址", "例如 192.168.1.10", &f.was.host),
            input("f-port", "端口", "22", &f.was.port.to_string()),
        ]}),
        small("用户"),
        input("f-user", "用户", "", &f.was.user),
        small("登录方式"),
        json!({"type": "toolbar", "children": [
            auth("密码", AuthMethod::Password, 0), auth("私钥", AuthMethod::Key, 1), auth("ssh-agent", AuthMethod::Agent, 2)
        ]}),
    ];
    if f.auth == AuthMethod::Key {
        let mut key = input("f-key", "私钥文件", "例如 ~/.ssh/id_ed25519", &f.was.key);
        key["seq"] = f.key_seq.into();
        kids.push(small("私钥文件"));
        kids.push(json!({"type": "toolbar", "children": [key, button("选…", "pick-key", json!([]))]}));
    }
    kids.push(small("跳板机（点一下换下一台）"));
    kids.push(json!({"type": "toolbar", "children": [button(&jump, "jump-next", json!([]))]}));
    if !f.error.is_empty() {
        kids.push(json!({"type": "text", "text": f.error, "style": "strong", "label": "表单:错误"}));
    }
    let fields: Vec<Value> = ["f-name", "f-host", "f-port", "f-user", "f-key"].iter().map(|k| json!({"input": k})).collect();
    let mut save = button("保存", "save", fields.into());
    save["tone"] = "primary".into();
    kids.push(json!({"type": "toolbar", "children": [save, button("取消", "cancel", json!([]))]}));
    kids
}

fn page(st: &St) -> Value {
    let kids = match &st.ui.form {
        Some(f) => form(st, f),
        None => list(st),
    };
    json!({"type": "page", "children": kids})
}

/// 现在该是什么样，发给每个视图。
pub fn refresh(st: &St, cx: &Ctx<St>) {
    let page = page(st);
    for v in cx.views() {
        let _ = cx.ui(v, &page);
    }
}

/// 打开表单：新加的 `h` 是空的。
fn open_form(st: &mut St, cx: &Ctx<St>, h: Option<Host>) {
    let h = h.unwrap_or_else(|| Host {
        user: std::env::var("USER").unwrap_or_default(),
        ..Host::default()
    });
    st.ui.seq += 1;
    st.ui.form = Some(Form {
        id: h.id.clone(),
        auth: h.auth,
        jump: h.jump.clone(),
        error: String::new(),
        was: h,
        seq: st.ui.seq,
        key_seq: st.ui.seq,
    });
    refresh(st, cx);
}

/// 导入 `~/.ssh/config` 主机，先写盘成功后再提示结果；失败时回滚列表。
fn do_import(st: &mut St, cx: &Ctx<St>) {
    let home = crate::home();
    let user = std::env::var("USER").unwrap_or_default();
    let before = st.store.clone();
    let r = crate::import::import(&mut st.store, &home.join(".ssh/config"), &home, &user);
    // 先写盘，写成了才提示导入了几台；写盘失败则回滚列表
    if !st.changed(cx, true) {
        st.store = before;
        ui_after_failed_import(st, cx);
        return;
    }
    let mut text = format!("导入了 {} 台，跳过 {} 台（已经有了）", r.added, r.skipped);
    for n in &r.notes {
        text.push('；');
        text.push_str(n);
    }
    let _ = cx.notify(if r.notes.is_empty() { Level::Info } else { Level::Warn }, &text);
}

fn ui_after_failed_import(st: &St, cx: &Ctx<St>) {
    let _ = cx.notify(Level::Warn, "没导入：主机列表存不了，原因在列表上方");
    refresh(st, cx);
}

/// 能当 `id` 的跳板的：不是它自己，跳板链里也不经过它（不然绕回来）。
fn jump_options(st: &St, id: &str) -> Vec<String> {
    let mut v = vec![String::new()];
    for h in st.store.hosts() {
        let loops = !id.is_empty() && st.store.chain(&h.id).is_ok_and(|c| c.iter().any(|x| x.id == id));
        if h.id != id && !loops {
            v.push(h.id.clone());
        }
    }
    v
}

fn arg(a: &[Value], i: usize) -> String {
    a.get(i).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn save(st: &mut St, cx: &Ctx<St>, a: &[Value]) -> Result<(), Error> {
    let Some(f) = &st.ui.form else { return Ok(()) };
    let (name, host, port, user, key) = (arg(a, 0), arg(a, 1), arg(a, 2), arg(a, 3), arg(a, 4));
    let port = if port.is_empty() {
        Some(22)
    } else {
        port.parse::<u16>().ok().filter(|p| *p > 0)
    };
    let error = match (host.is_empty(), user.is_empty(), port, f.auth == AuthMethod::Key && key.is_empty()) {
        (true, ..) => "要写地址",
        (_, true, ..) => "要写用户",
        (_, _, None, _) => "端口是 1 到 65535",
        (.., true) => "要选私钥文件",
        _ => "",
    };
    if !error.is_empty() {
        if let Some(f) = st.ui.form.as_mut() {
            f.error = error.into();
        }
        refresh(st, cx);
        return Ok(());
    }
    let h = Host {
        id: f.id.clone(),
        // 名字空着：存成「用户@地址」（避免留空时只显示地址）
        name: if name.is_empty() { format!("{user}@{host}") } else { name },
        host,
        port: port.unwrap_or(22),
        user,
        auth: f.auth,
        key: if f.auth == AuthMethod::Key { key } else { String::new() },
        jump: f.jump.clone(),
        last_unix_ms: st.store.host(&f.id).map_or(0, |h| h.last_unix_ms),
    };
    let old = st.store.host(&f.id).cloned();
    let id = st.store.upsert(h.clone());
    if !st.changed(cx, true) {
        // 写盘失败：放回原来的，表单留着
        match &old {
            Some(o) => drop(st.store.upsert(o.clone())),
            None => drop(st.store.remove(&id)),
        }
        if let Some(f) = st.ui.form.as_mut() {
            f.error = "存不了，原因在列表上方".into();
        }
        refresh(st, cx);
        return Ok(());
    }
    // 连法改了：钥匙串里存的对不上了，删掉
    if old.is_some_and(|o| o.login_changed(&h)) {
        let _ = st.secrets.send(crate::SecOp::Delete(id.clone()));
    }
    st.ui.form = None;
    st.ui.sel = Some(id);
    refresh(st, cx);
    Ok(())
}

pub fn wire(app: App<St>) -> App<St> {
    app.on_open(|st, cx, view, _, _| {
        refresh(st, cx);
        // 第一次打开时询问是否导入 ~/.ssh/config
        if !st.store.import_asked() {
            cx.confirm(
                view,
                "导入主机",
                "要从 ~/.ssh/config 导入主机吗？",
                &["导入", "不导入"],
                None,
                Some(1),
                |st, cx, a| {
                    if matches!(a, Answer::Button(_)) && !st.store.import_asked() {
                        st.store.set_import_asked();
                        if matches!(a, Answer::Button(0)) {
                            do_import(st, cx);
                        } else {
                            st.changed(cx, true);
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
    })
    .on("select", |st, cx, _, a| {
        st.ui.sel = Some(arg(a, 0));
        refresh(st, cx);
        Ok(())
    })
    .on("add", |st, cx, _, _| {
        open_form(st, cx, None);
        Ok(())
    })
    .on("edit", |st, cx, _, _| {
        let h = st.ui.sel.as_ref().and_then(|s| st.store.host(s)).cloned();
        if h.is_some() {
            open_form(st, cx, h);
        }
        Ok(())
    })
    .on("import", |st, cx, _, _| {
        st.store.set_import_asked();
        do_import(st, cx);
        Ok(())
    })
    .on("delete", |st, cx, view, _| {
        let Some(h) = st.ui.sel.as_ref().and_then(|s| st.store.host(s)).cloned() else {
            return Ok(());
        };
        let n = st.shells_through(&h.id);
        if n == 0 {
            st.delete(cx, &h.id);
            return Ok(());
        }
        // 正连着的先问一声
        cx.confirm(
            view,
            "删主机",
            &format!("{} 正连着 {n} 块终端，删了它们会断开。删吗？", h.name),
            &["删", "不删"],
            Some(0),
            Some(1),
            move |st, cx, a| {
                if matches!(a, Answer::Button(0)) {
                    st.delete(cx, &h.id);
                }
                Ok(())
            },
        )?;
        Ok(())
    })
    .on("auth", |st, cx, _, a| {
        if let Some(f) = st.ui.form.as_mut() {
            f.auth = match a.first().and_then(Value::as_i64) {
                Some(1) => AuthMethod::Key,
                Some(2) => AuthMethod::Agent,
                _ => AuthMethod::Password,
            };
        }
        refresh(st, cx);
        Ok(())
    })
    .on("pick-key", |_, cx, view, _| {
        let start = crate::home().join(".ssh");
        cx.pick_file(view, "选私钥文件", start.to_str(), |st, cx, r| {
            if let (Ok(p), Some(f)) = (r, st.ui.form.as_mut()) {
                st.ui.seq += 1;
                (f.was.key, f.key_seq) = (p, st.ui.seq);
                refresh(st, cx);
            }
            Ok(())
        })?;
        Ok(())
    })
    .on("jump-next", |st, cx, _, _| {
        if let Some(f) = &st.ui.form {
            let opts = jump_options(st, &f.id);
            let i = opts.iter().position(|o| *o == f.jump).map_or(0, |i| (i + 1) % opts.len());
            let next = opts[i].clone();
            if let Some(f) = st.ui.form.as_mut() {
                f.jump = next;
            }
        }
        refresh(st, cx);
        Ok(())
    })
    .on("save", |st, cx, _, a| save(st, cx, a))
    .on("cancel", |st, cx, _, _| {
        st.ui.form = None;
        refresh(st, cx);
        Ok(())
    })
}
