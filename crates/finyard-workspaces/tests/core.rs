//! 接真核心：把工作区插件、对话插件按发行时的样子摆成内置插件，由核心起，`host.worktree` 由核心把关、真的跑 `git`。
#[path = "../../finyard-chat/tests/common/mod.rs"]
mod common;
mod host;
use common::*;
use finyard_plugin::serde_json::json;
use host::*;
use std::path::Path;

#[test]
fn whole_loop_through_the_real_core() {
    let tmp = Tmp::new("core");
    let shop = repo(&tmp, "shop");
    let data = tmp.0.join("home/data").join(WS);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("repos.json"), json!({"v": 1, "repos": [shop]}).to_string()).unwrap();
    let mut c = Core::start(&tmp.0, &[WS, CHAT]);
    // 核心认这份清单、准它用 host.worktree
    c.cb(WS, "show", json!([1]));
    c.until("读到仓库", |c| c.row("main").is_some_and(|r| r["sub"] == "干净"));
    // 建好就开对话：对话插件自己换到这个工作区的新对话
    c.cb(WS, "form-open", json!([]));
    c.cb(WS, "create", json!(["task/core", "", true]));
    c.until("建好", |c| c.row("task/core").is_some_and(|r| r["sub"] == "干净"));
    let path = tmp.path("shop-task-core");
    c.until("对话插件换过去", |c| {
        c.prop(CHAT, "title") == "新对话" && c.prop(CHAT, "meta").to_string().contains(&path)
    });
    // 对话插件也经核心认出了工作区
    c.until("认出工作区", |c| c.prop(CHAT, "bar").to_string().contains("工作区 task/core"));
    // 有改动：两个确认框都答了才删
    std::fs::write(Path::new(&path).join("new.txt"), "x").unwrap();
    c.cb(WS, "act", json!(["clean"]));
    assert!(c.yes()["danger"].is_null());
    let second = c.yes();
    assert!(second["danger"] == 0 && second["text"].as_str().unwrap().contains("没跟踪 1"), "{second}");
    c.until("清掉", |c| c.row("task/core").is_none());
    assert!(!Path::new(&path).exists());
    assert!(git(&shop, &["branch"]).contains("task/core"));
    c.stop();
}
