use super::*;
use finyard_plugin::Peer;

fn fleet(sums: Vec<Value>) -> Fleet {
    let mut f = Fleet::default();
    let p = Peer {
        id: "a.v1".into(),
        name: "Mock V1".into(),
        caps: vec!["agent".into()],
        state: "up".into(),
    };
    f.peer(&p);
    f.put_sums("a.v1", &json!({"list": sums}));
    f
}

fn sum(conv: &str, cwd: &str, state: &str, updated: u64) -> Value {
    json!({"conv": conv, "title": conv, "cwd": cwd, "state": state, "updated_ms": updated, "rev": updated, "turns": 1, "total_usd": 0.1, "bg": 0})
}

fn repo(root: &str, wts: &[(&str, &str)]) -> Repo {
    let list: Vec<Value> = wts
        .iter()
        .enumerate()
        .map(|(i, (path, b))| json!({"wt_id": format!("wt-{b}"), "path": path, "branch": b, "head": "0123456789", "main": i == 0}))
        .collect();
    let mut r = Repo::new(root);
    r.take_list(&json!({"list": list, "truncated": false}));
    r
}

/// 没带 `wt_id` 的按文件夹认，取最里面的；名字只是开头一样的不算；带了 `wt_id` 的只认号。
#[test]
fn sessions_land_in_the_right_workspace() {
    let repos = [repo("/w/shop", &[("/w/shop", "main"), ("/w/shop/wt/a", "a"), ("/w/shop-b", "b")])];
    let mut by_id = sum("id", "/w/shop", "idle", 1);
    by_id["worktree"] = json!("wt-0123456789abcdef");
    let f = fleet(vec![
        sum("in-main", "/w/shop/src", "idle", 1),
        sum("in-a", "/w/shop/wt/a/src", "idle", 1),
        sum("in-b", "/w/shop-b", "idle", 1),
        sum("out", "/w/shop-c", "idle", 1),
        by_id,
    ]);
    let b = Board::new(&f, &repos, &Since::default(), 10);
    let at = |c: &str| b.find_sess(&Id::new("a.v1", c)).unwrap().wt;
    assert_eq!(
        (at("in-main"), at("in-a"), at("in-b"), at("out")),
        (Some((0, 0)), Some((0, 1)), Some((0, 2)), None)
    );
    // 号对不上登记的（例如那个工作区还没读到）：退回按文件夹认
    assert_eq!(at("id"), Some((0, 0)));
    assert_eq!(b.here((0, 0)).count(), 2);
}

/// 刚读回来的列表：还在的工作区留着上次的状态，没了的去掉，裸仓库自己那一项不列。
#[test]
fn reload_keeps_known_status() {
    let mut r = repo("/w/shop", &[("/w/shop", "main"), ("/w/a", "a")]);
    r.wts[1].take_status(&json!({"branch": "a", "head": "ff", "upstream": "origin/a", "ahead": 2, "behind": 1, "staged": 1, "conflicted": 2}));
    let line = |w: &Wt| w.brief();
    assert_eq!(
        (line(&r.wts[0]), line(&r.wts[1])),
        ("在看…".into(), "有改动 3（冲突 2） · 领先 2 · 落后 1".into())
    );
    r.take_list(&json!({"list": [
        {"wt_id": "wt-bare", "path": "/w/shop.git", "bare": true, "main": true},
        {"wt_id": "wt-a", "path": "/w/a", "branch": null, "head": "abcdef0123"},
        {"wt_id": "wt-x", "path": "/w/x", "branch": "x", "prunable": true},
    ]}));
    let got: Vec<(&str, String)> = r.wts.iter().map(|w| (w.name.as_str(), w.brief())).collect();
    assert_eq!(
        got,
        [("游离 abcdef0", "有改动 3（冲突 2） · 领先 2 · 落后 1".into()), ("x", "文件夹没了".into())]
    );
}

/// 一组太多时截住，总行数守住主程序的上限。
#[test]
fn rows_stay_within_the_limit() {
    let many: Vec<Value> = (0..3000).map(|i| sum(&format!("c{i}"), "/w", "idle", i)).collect();
    let f = fleet(many);
    let b = Board::new(&f, &[], &Since::default(), 5000);
    let rows = b.overview("");
    assert!(rows.len() <= MAX_ROWS, "{}", rows.len());
    assert_eq!(rows[0]["gcount"], "3000");
    assert!(rows.last().unwrap()["gtext"].as_str().unwrap().starts_with("还有 "));
    assert!(finyard_plugin::proto::rows(&json!(rows)) <= finyard_plugin::proto::Limits::DEFAULT.list_rows);
}

/// 最满的时候：左边一整列，右边是会话最多的工作区或者仓库最多的表，整棵树主程序照收，一处都不降级。
#[test]
fn a_full_page_stays_within_the_limit() {
    let many: Vec<Value> = (0..3000).map(|i| sum(&format!("c{i}"), "/w/shop", "idle", i)).collect();
    let f = fleet(many);
    let wts: Vec<(String, String)> = (0..600).map(|i| (format!("/w/shop-{i}"), format!("b{i}"))).collect();
    let mut all: Vec<(&str, &str)> = vec![("/w/shop", "main")];
    all.extend(wts.iter().map(|(p, b)| (p.as_str(), b.as_str())));
    let repos = [repo("/w/shop", &all)];
    let b = Board::new(&f, &repos, &Since::default(), 5000);
    let detail = b.detail("w:wt-main");
    assert_eq!(detail["here"].as_array().unwrap().len(), MAX_HERE);
    let names: Vec<String> = (0..repos::MAX).map(|i| format!("/work/repo-{i}")).collect();
    for (rows, form) in [(b.overview(""), false), (b.spaces("w:wt-main"), false), (b.spaces(""), true)] {
        assert_eq!(rows.len(), MAX_ROWS);
        assert!(rows.last().unwrap()["gtext"].as_str().unwrap().contains("放不下"));
        let page = ui::page(&ui::Page {
            tab: 0,
            counts: "数",
            banner: "ACP 没在跑",
            rows: &rows,
            detail: &detail,
            form: form.then(|| ui::Form {
                repos: names.iter().map(|n| (n.as_str(), n.as_str())).collect(),
                root: &names[0],
                named: true,
                busy: false,
                path: "/work/x".into(),
                err: "",
                seq: 1,
            }),
        });
        let (_, bad) = finyard_plugin::decl::parse(&page).unwrap();
        assert_eq!(bad, [], "用了 {} 个节点", finyard_plugin::decl::count(&page));
    }
}

#[test]
fn keys_and_names() {
    let id = Id::new("finyard.acp", "a/b:c");
    assert!(matches!(Key::parse(&sess_key(&id)), Key::Sess(x) if x == id));
    assert!(matches!(Key::parse("w:wt-1"), Key::Wt("wt-1")));
    for bad in ["", "s", "s:", "x:1", "号"] {
        assert!(matches!(Key::parse(bad), Key::None), "{bad}");
    }
    let mut all = [Repo::new("/a/app"), Repo::new("/b/app"), Repo::new("/b/lib.git"), Repo::new("/app")];
    name_all(&mut all);
    assert_eq!(all.map(|r| r.name), ["a/app", "b/app", "lib", "app"]);
}

/// 侧栏模式：彻底消除旧版「选一行看详情」，三级折叠树带 5 态圆点且整棵树不超声明式节点配额。
#[test]
fn sidebar_tree_has_no_legacy_detail_and_maps_state5() {
    let mut f = fleet(vec![
        sum("c-ask", "/w/shop", "waiting", 100),
        sum("c-run", "/w/shop", "running", 200),
        sum("c-idle", "/w/shop-feat", "idle", 300),
        sum("c-broken", "/w/shop-feat", "broken", 400),
    ]);
    f.mark_live_for_test("a.v1");
    let repos = [repo("/w/shop", &[("/w/shop", "main"), ("/w/shop-feat", "feat/x")])];
    let b = Board::new(&f, &repos, &Since::default(), 5000);
    let items = b.sidebar_tree(&HashSet::new(), &HashSet::new(), Some("wt-main"), Some("a.v1/c-run"));
    let page = ui::sidebar_page(&ui::SidebarPage {
        banner: "",
        items: &items,
        form: None,
    });
    let text = serde_json::to_string(&page).unwrap();
    assert!(!text.contains("选一行看详情"), "侧栏模式绝不能出现旧版宽栏详情占位");
    assert!(!text.contains("\"type\":\"split\""), "侧栏模式应为单列折叠树而非双栏 split");
    let (_, bad) = finyard_plugin::decl::parse(&page).unwrap();
    assert_eq!(bad, []);

    // 验证仓库 -> 工作区 -> 会话三级与 5 态圆点映射
    assert!(items.iter().any(|x| x["key"] == "sb/r:/w/shop"));
    assert!(items.iter().any(|x| x["key"] == "sb/w:wt-main"));
    assert!(
        items
            .iter()
            .any(|x| x["key"] == "sb/s:a.v1/c-ask" && x["status"] == "ask" && x["hl"] == "待拍板")
    );
    assert!(
        items
            .iter()
            .any(|x| x["key"] == "sb/s:a.v1/c-run" && x["status"] == "run" && x["selected"] == true)
    );
    assert!(
        items
            .iter()
            .any(|x| x["key"] == "sb/s:a.v1/c-broken" && x["status"] == "error" && x["hl"] == "异常")
    );

    // 折叠仓库后其工作区与会话收起
    let mut collapsed = HashSet::new();
    collapsed.insert("/w/shop".to_string());
    let folded = b.sidebar_tree(&collapsed, &HashSet::new(), None, None);
    assert_eq!(folded.len(), 1);
    assert_eq!(folded[0]["key"], "sb/r:/w/shop");
}
