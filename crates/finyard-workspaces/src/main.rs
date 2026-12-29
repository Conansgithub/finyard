//! 工作区总览插件（`finyard.workspaces`）：登记的 git 仓库、它们的工作区（`git worktree`）、全部代理的会话，按 5 态放在一张表里。
//!
//! - 会话经 `finyard_chat::fleet` 从全部 `agent` 提供方拿，只看不改；打开、开新对话请对话插件做（`finyard_chat::jump`）。
//! - 工作区只经核心的 `host.worktree` 列、建、看、删，自己不跑 `git`。核心同时最多跑 4 个，这里最多占 2 个，
//!   回 `busy` 的等一会儿再来；人点的排在定时刷新的前面。
//! - 清理工作区分两步：先普通确认，不带 `force` 去删；核心说有没提交的改动，再给人看有多少、要人再点一次危险确认，
//!   而且真删之前再看一眼，和给人看的不一样就重新问。
//! - 没开视图时不问 `git`、不画，只收会话的事件。
use finyard_chat::fleet::{self, Fleet, Moved, Owner};
use finyard_chat::jump::{self, Jump};
use finyard_chat::place::git_root;
use finyard_chat::{code, now_ms, s, why};
use finyard_plugin::agent::{CAP as AGENT_CAP, State5};
use finyard_plugin::proto::{HOST_CONTEXT_CB, Level};
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{Answer, App, Ctx, Error};
use finyard_workspaces::{Board, Key, Repo, Since, Status, Wt, agents, name_all, repos, ui};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WORKTREE: &str = "host.worktree";
/// 核心一次最多 50 秒，协议说自己的超时设到 60 秒。
const GIT_WAIT: Duration = Duration::from_secs(60);
/// 同时最多几个 `host.worktree` 的调用。
const GIT_AT_ONCE: usize = 2;
/// 回 `busy` 以后隔多久再来、最多来几次。
const BUSY_WAIT: Duration = Duration::from_millis(500);
const BUSY_TRIES: u32 = 40;
/// 开着视图时隔多久把全部工作区问一遍（人在别处用 `git` 改的也跟得上）。
const ROUND: Duration = Duration::from_secs(60);
/// 有东西变了就马上画，但两次之间至少隔这么久：会话出字时摘要来得很密，合在一起画。
const DRAW_GAP: Duration = Duration::from_millis(100);
const TICK: Duration = Duration::from_millis(250);
/// 请对话插件打开以后等多久还没拿走，就告诉人自己去开一个对话分区。
const JUMP_WAIT: Duration = Duration::from_millis(1500);
/// 每个提供方自己往下拿几页会话。再早的在对话插件里翻。
const PAGES: usize = 5;

type Then = Box<dyn FnOnce(&mut Ws, &Ctx<Ws>, Result<Value, Error>) -> Result<(), Error>>;

/// 一个排着的 `host.worktree` 调用。
struct Git {
    method: &'static str,
    args: Value,
    tries: u32,
    /// 回过 `busy` 的，到这时才再来
    after: Option<Instant>,
    then: Then,
}

/// 「新建工作区」那张表。
#[derive(Clone, Default)]
struct Form {
    root: String,
    branch: String,
    err: String,
    /// 正在建
    busy: bool,
}

#[derive(Default)]
struct View {
    /// 固定工作台左侧边栏紧凑折叠树模式（由壳层 `ViewOpen.context.mode == "sidebar"` 开启）
    sidebar: bool,
    /// 固定工作台「代理管理」完整面板模式（由壳层 `ViewOpen.context.mode == "agents"` 开启）
    agents_mode: bool,
    collapsed_repos: HashSet<String>,
    collapsed_wts: HashSet<String>,
    active_wt: Option<String>,
    active_conv: Option<String>,
    /// 0 会话（5 态总览）、1 工作区（按仓库）
    tab: i64,
    sel: String,
    form: Option<Form>,
    /// 开一次表加一：主程序把输入框清空、给它焦点
    form_seq: i64,
    /// 上次发出去的那棵树
    tree: Value,
}

impl View {
    fn apply_context(&mut self, ctx: &Value) {
        if let Some(mode) = ctx.get("mode").and_then(Value::as_str) {
            self.sidebar = mode == "sidebar";
            self.agents_mode = mode == "agents";
        }
        if let Some(v) = ctx.get("active_wt") {
            self.active_wt = v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        }
        if let Some(v) = ctx.get("active_conv") {
            self.active_conv = v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        }
    }
}

#[derive(Default)]
struct Ws {
    fleet: Fleet,
    since: Since,
    repos: Vec<Repo>,
    /// 自己的数据目录。`None` 是没有（不是主程序起的）或者不能写，这次登记的只在内存里
    dir: Option<PathBuf>,
    /// 启动时读登记出的错，等有视图了再说
    trouble: Option<String>,
    views: BTreeMap<u64, View>,
    git: VecDeque<Git>,
    running: usize,
    /// 正在建的路径：几个一起建时不撞名
    making: HashSet<String>,
    /// 正在清理的工作区
    cleaning: HashSet<String>,
    round: Option<Instant>,
    dirty: bool,
    drawn: Option<Instant>,
    /// 上次因为有东西变了而画的时刻。每秒走字的那次不算：不然正好撞上的变化要白等一轮
    changed_at: Option<Instant>,
    jumped: Option<(PathBuf, Instant)>,
    /// 「代理管理」面板运行态（复用本进程 `SLOT_AGENTS`，不新增第 9 个进程）
    agent_mgr: agents::AgentMgrState,
    /// 最近一次已同步给主壳的显式默认代理，避免重复导航消息
    last_synced_default: Option<Option<String>>,
}

impl Owner for Ws {
    fn fleet(&mut self) -> &mut Fleet {
        &mut self.fleet
    }

    fn fleet_changed(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        // 刚干完活的会话：它那个工作区多半有了新改动
        let done = self.since.track(&self.fleet, now_ms());
        if !done.is_empty() && !self.views.is_empty() {
            let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
            let paths: Vec<String> = done.iter().filter_map(|id| b.find_sess(id)?.wt).map(|at| b.wt(at).path.clone()).collect();
            for p in paths {
                self.look(cx, p)?;
            }
        }
        if let Some(prov) = self.acp_provider()
            && let Some(p) = self.fleet.get(&prov)
            && p.v1_1
        {
            self.sync_default_to_shell(cx, p.ext.default_backend.clone(), false)?;
        }
        if self.has_agents_view() && self.acp_provider().is_some() && !self.agent_mgr.loaded && !self.agent_mgr.loading {
            self.load_catalog(cx)?;
        }
        self.changed(cx)
    }
}

impl Ws {
    // ---------------- 画 ----------------

    /// 有东西变了：离上次画够久就现在画，不够的等下一次 `tick`。
    fn changed(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        if self.changed_at.is_some_and(|t| t.elapsed() < DRAW_GAP) {
            self.dirty = true;
            return Ok(());
        }
        self.changed_at = Some(Instant::now());
        self.draw(cx)
    }

    fn draw(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        self.dirty = false;
        if self.views.is_empty() {
            return Ok(());
        }
        self.drawn = Some(Instant::now());
        let acp_up = self.acp_provider().is_some();
        let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
        let (counts, banner) = (b.counts(), self.fleet.banner(None));
        for (view, v) in &mut self.views {
            let form = v.form.as_ref().map(|f| ui::Form {
                repos: self.repos.iter().map(|r| (r.root.as_str(), r.name.as_str())).collect(),
                root: &f.root,
                named: !f.branch.is_empty(),
                busy: f.busy,
                path: repos::plan(&f.root, &f.branch, |p| taken(&self.making, p)).unwrap_or_default(),
                err: &f.err,
                seq: v.form_seq,
            });
            let tree = if v.agents_mode {
                agents::agents_page(&self.agent_mgr, acp_up, &banner)
            } else if v.sidebar {
                let items = b.sidebar_tree(&v.collapsed_repos, &v.collapsed_wts, v.active_wt.as_deref(), v.active_conv.as_deref());
                ui::sidebar_page(&ui::SidebarPage {
                    banner: &banner,
                    items: &items,
                    form,
                })
            } else {
                let rows = if v.tab == 0 { b.overview(&v.sel) } else { b.spaces(&v.sel) };
                ui::page(&ui::Page {
                    tab: v.tab,
                    counts: &counts,
                    banner: &banner,
                    rows: &rows,
                    detail: &b.detail(&v.sel),
                    form,
                })
            };
            if v.tree != tree {
                cx.ui(*view, &tree)?;
                v.tree = tree;
            }
        }
        Ok(())
    }

    /// 每 250 毫秒：攒着的画出来，「干了 40 秒」一秒走一次；到点的重试和刷新。
    fn tick(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        self.pump(cx)?;
        if let Some((dir, _)) = self.jumped.take_if(|j| j.1.elapsed() >= JUMP_WAIT)
            && jump::waiting(&dir)
        {
            cx.notify(Level::Info, "在任意一个分区里选「对话」，就会直接打开")?;
        }
        if self.views.is_empty() {
            return Ok(());
        }
        if self.round.is_none_or(|t| t.elapsed() >= ROUND) {
            self.refresh(cx)?;
        }
        if self.dirty || self.drawn.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.draw(cx)
        } else {
            Ok(())
        }
    }

    // ---------------- 调 host.worktree ----------------

    /// 排一个。`first` 是人点的，放在最前面。同样的问法（`list`、`status`）已经排着的不再排。
    fn ask(&mut self, cx: &Ctx<Ws>, first: bool, method: &'static str, args: Value, then: Then) -> Result<(), Error> {
        let g = Git {
            method,
            args,
            tries: 0,
            after: None,
            then,
        };
        if first {
            self.git.push_front(g);
        } else if !self.git.iter().any(|x| x.method == g.method && x.args == g.args) {
            self.git.push_back(g);
        }
        self.pump(cx)
    }

    /// 有空位就发出去。
    fn pump(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        let now = Instant::now();
        while self.running < GIT_AT_ONCE
            && let Some(i) = self.git.iter().position(|g| g.after.is_none_or(|t| t <= now))
        {
            let g = self.git.remove(i).expect("刚找到");
            self.running += 1;
            cx.call_then_timeout(WORKTREE, g.method, g.args.clone(), GIT_WAIT, move |m: &mut Ws, cx, r| {
                m.running -= 1;
                match r {
                    // 别人占满了：放回去等一会儿
                    Err(e) if code(&e) == "busy" && g.tries < BUSY_TRIES => m.git.push_front(Git {
                        tries: g.tries + 1,
                        after: Some(Instant::now() + BUSY_WAIT),
                        ..g
                    }),
                    r => (g.then)(m, cx, r)?,
                }
                m.pump(cx)
            })?;
        }
        Ok(())
    }

    /// 全部仓库重问一遍。
    fn refresh(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        self.round = Some(Instant::now());
        let roots: Vec<String> = self.repos.iter().map(|r| r.root.clone()).collect();
        roots.into_iter().try_for_each(|r| self.reload(cx, r))
    }

    /// 问一个仓库有哪些工作区，接着问每一个的状态。
    fn reload(&mut self, cx: &Ctx<Ws>, root: String) -> Result<(), Error> {
        let args = json!({"repo_root": root});
        let then = move |m: &mut Ws, cx: &Ctx<Ws>, r: Result<Value, Error>| {
            // 问的时候人把它取消登记了
            let Some(repo) = m.repos.iter_mut().find(|x| x.root == root) else {
                return Ok(());
            };
            match r {
                Ok(v) => {
                    repo.take_list(&v);
                    let paths: Vec<String> = repo.wts.iter().filter(|w| !w.gone).map(|w| w.path.clone()).collect();
                    for p in paths {
                        m.look(cx, p)?;
                    }
                }
                Err(e) => repo.err = explain(&e),
            }
            m.changed(cx)
        };
        self.ask(cx, false, "list", args, Box::new(then))
    }

    /// 问一个工作区的状态。
    fn look(&mut self, cx: &Ctx<Ws>, path: String) -> Result<(), Error> {
        let args = json!({"worktree_path": path});
        let then = move |m: &mut Ws, cx: &Ctx<Ws>, r: Result<Value, Error>| {
            let Some(w) = m.repos.iter_mut().flat_map(|x| &mut x.wts).find(|w| w.path == path) else {
                return Ok(());
            };
            match r {
                Ok(v) => w.take_status(&v),
                Err(e) => (w.st, w.err) = (None, explain(&e)),
            }
            m.changed(cx)
        };
        self.ask(cx, false, "status", args, Box::new(then))
    }

    // ---------------- 仓库 ----------------

    /// 登记 `path` 所在的仓库。从哪个工作区、哪个子文件夹选的都一样，记的是主工作区。
    fn adopt(&mut self, cx: &Ctx<Ws>, view: u64, path: &str) -> Result<(), Error> {
        let Some(root) = git_root(Path::new(path)) else {
            return cx.notify(Level::Warn, "这个文件夹不在 git 仓库里，没登记");
        };
        let args = json!({"repo_root": root.to_string_lossy()});
        let then = move |m: &mut Ws, cx: &Ctx<Ws>, r: Result<Value, Error>| {
            let v = match r {
                Ok(v) => v,
                Err(e) => return cx.notify(Level::Error, &format!("没登记成：{}", explain(&e))),
            };
            let main = s(&v["list"][0], "path").to_string();
            if main.is_empty() {
                return cx.notify(Level::Error, "没登记成：核心没给出主工作区");
            }
            if !m.repos.iter().any(|x| x.root == main) {
                if m.repos.len() >= repos::MAX {
                    return cx.notify(Level::Warn, &format!("最多登记 {} 个仓库，先去掉用不着的", repos::MAX));
                }
                m.repos.push(Repo::new(&main));
                name_all(&mut m.repos);
                m.save(cx)?;
            }
            if let Some(v) = m.views.get_mut(&view) {
                (v.tab, v.sel) = (1, String::new());
            }
            let repo = m.repos.iter_mut().find(|x| x.root == main).expect("刚登记");
            repo.take_list(&v);
            let first_wt = repo.wts.first().map(|w| (w.id.clone(), w.path.clone(), w.name.clone()));
            let mut nav_first = None;
            if let (Some((wt_id, wt_path, wt_branch)), Some(v)) = (first_wt, m.views.get_mut(&view)) {
                v.sel = format!("w:{wt_id}");
                if v.sidebar {
                    v.active_wt = Some(wt_id.clone());
                    v.active_conv = None;
                    nav_first = Some((main.clone(), wt_id, wt_path, wt_branch));
                }
            }
            let paths: Vec<String> = repo.wts.iter().filter(|w| !w.gone).map(|w| w.path.clone()).collect();
            for p in paths {
                m.look(cx, p)?;
            }
            if let Some((repo_root, wt_id, cwd, branch)) = nav_first {
                let _ = cx.navigate(
                    "select_workspace",
                    json!({
                        "repo_root": repo_root,
                        "wt_id": wt_id,
                        "cwd": cwd,
                        "branch": branch,
                    }),
                );
            }
            m.draw(cx)
        };
        self.ask(cx, true, "list", args, Box::new(then))
    }

    /// 不再登记：只是不列了，仓库和工作区一个文件都不动。
    fn forget(&mut self, cx: &Ctx<Ws>, root: &str) -> Result<(), Error> {
        self.repos.retain(|r| r.root != root);
        name_all(&mut self.repos);
        self.save(cx)?;
        self.draw(cx)
    }

    fn save(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let roots: Vec<&str> = self.repos.iter().map(|r| r.root.as_str()).collect();
        match repos::save(dir, &roots) {
            Ok(()) => Ok(()),
            Err(e) => cx.notify(Level::Error, &format!("登记的仓库没存上，下次启动要重新登记：{e}")),
        }
    }

    // ---------------- 新建 ----------------

    /// 打开「新建工作区」。仓库默认用选中那一行的。
    fn form(&mut self, cx: &Ctx<Ws>, view: u64) -> Result<(), Error> {
        let Some(v) = self.views.get(&view) else { return Ok(()) };
        let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
        let at = match Key::parse(&v.sel) {
            Key::Sess(id) => b.find_sess(&id).and_then(|x| x.wt).map(|at| at.0),
            Key::Wt(id) => b.find_wt(id).map(|at| at.0),
            Key::Repo(root) => self.repos.iter().position(|r| r.root == root),
            Key::None => None,
        };
        let Some(root) = self.repos.get(at.unwrap_or(0)).map(|r| r.root.clone()) else {
            return cx.notify(Level::Info, "先登记一个仓库");
        };
        let v = self.views.get_mut(&view).expect("刚看过");
        v.form = Some(Form { root, ..Form::default() });
        v.form_seq += 1;
        self.draw(cx)
    }

    /// 建一个工作区。`chat` 是建好就在里面开新对话。
    fn create(&mut self, cx: &Ctx<Ws>, view: u64, branch: &str, base: &str, chat: bool) -> Result<(), Error> {
        let Some(f) = self.views.get_mut(&view).and_then(|v| v.form.as_mut()).filter(|f| !f.busy) else {
            return Ok(());
        };
        let (branch, base, root) = (branch.trim().to_string(), base.trim(), f.root.clone());
        f.branch.clone_from(&branch);
        let making = &self.making;
        let Some(path) = repos::plan(&root, &branch, |p| taken(making, p)) else {
            f.err = if branch.is_empty() {
                "写一个分支名".into()
            } else {
                "这个分支名排不出文件夹名，换一个".into()
            };
            return self.draw(cx);
        };
        (f.busy, f.err) = (true, String::new());
        let mut args = json!({"repo_root": root, "branch": branch, "path": path});
        if !base.is_empty() {
            args["base"] = json!(base);
        }
        self.making.insert(path.clone());
        let then = move |m: &mut Ws, cx: &Ctx<Ws>, r: Result<Value, Error>| {
            m.making.remove(&path);
            let v = match r {
                Ok(v) => v,
                Err(e) => {
                    let text = explain(&e);
                    // 表还开着就写在表里，关了的（人走开了）发通知
                    match m.views.get_mut(&view).and_then(|v| v.form.as_mut()).filter(|f| f.busy) {
                        Some(f) => (f.busy, f.err) = (false, text),
                        None => cx.notify(Level::Error, &format!("工作区 {branch} 没建成：{text}"))?,
                    }
                    // 超时的可能其实建好了：重问一遍
                    m.reload(cx, root)?;
                    return m.draw(cx);
                }
            };
            let mut w = Wt {
                id: s(&v, "wt_id").into(),
                path: s(&v, "path").into(),
                ..Wt::default()
            };
            w.take_status(&v);
            let (id, cwd, branch_name) = (w.id.clone(), w.path.clone(), w.name.clone());
            if let Some(repo) = m.repos.iter_mut().find(|x| x.root == root)
                && !repo.wts.iter().any(|x| x.id == id)
            {
                repo.wts.push(w);
            }
            let mut sidebar_mode = false;
            if let Some(v) = m.views.get_mut(&view).filter(|v| v.form.as_ref().is_some_and(|f| f.busy)) {
                v.form = None;
                (v.tab, v.sel) = (1, format!("w:{id}"));
                sidebar_mode = v.sidebar;
                if sidebar_mode {
                    v.active_wt = Some(id.clone());
                    v.active_conv = None;
                }
            }
            m.reload(cx, root.clone())?;
            if sidebar_mode {
                let action = if chat { "new_conv" } else { "select_workspace" };
                let _ = cx.navigate(
                    action,
                    json!({
                        "repo_root": root,
                        "wt_id": id,
                        "cwd": cwd,
                        "branch": branch_name,
                    }),
                );
            } else if chat {
                m.jump(cx, Jump::New { cwd })?;
            }
            m.draw(cx)
        };
        self.ask(cx, true, "create", args, Box::new(then))?;
        self.draw(cx)
    }

    // ---------------- 清理 ----------------

    /// 清理一个工作区，第一步：普通确认。
    fn clean(&mut self, cx: &Ctx<Ws>, view: u64, id: &str) -> Result<(), Error> {
        let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
        let Some(at) = b.find_wt(id) else { return Ok(()) };
        let (w, root) = (b.wt(at), &b.repos[at.0].root);
        if w.main || self.cleaning.contains(&w.path) {
            return Ok(());
        }
        let name = b.place(at);
        let mut text = format!("会删掉文件夹：\n{}\n", w.path);
        text += &if w.detached {
            format!(
                "它不在任何分支上（{}）：只在这里提交过的，删了以后很难找回来。要留就先取消，给它建一个分支。",
                w.name
            )
        } else {
            format!("分支 {} 和已经提交的都留着。", w.name)
        };
        // 这些不算改动，核心不会拦，得先说
        text += "\n被 git 忽略的文件（例如 .env、编译出来的）会一起删掉。";
        // 进程还在的会话，和其中正忙着的
        let live = b.here(at).filter(|x| x.st != State5::Stopped).count();
        let busy = b.here(at).filter(|x| !matches!(x.st, State5::Stopped | State5::Idle)).count();
        if busy > 0 {
            text += &format!("\n\n有 {busy} 个会话正在里面干活或者等着，删了它们接着干会出错。");
        } else if live > 0 {
            text += &format!("\n\n里面有 {live} 个会话的进程还开着，删了以后接着说话会出错。");
        }
        let t = Target {
            view,
            root: root.clone(),
            wt_id: w.id.clone(),
            path: w.path.clone(),
            name: name.clone(),
            left: if w.detached { "" } else { "，分支还在" },
        };
        cx.confirm(
            view,
            &format!("清理工作区 {name}？"),
            &text,
            &["清理", "取消"],
            (busy > 0 || w.detached).then_some(0),
            Some(1),
            move |m: &mut Ws, cx, a| if a == Answer::Button(0) { m.remove(cx, t, false) } else { Ok(()) },
        )?;
        Ok(())
    }

    /// 真的去删。`force` 只在人答过第二个确认框以后才是真。
    fn remove(&mut self, cx: &Ctx<Ws>, t: Target, force: bool) -> Result<(), Error> {
        if !self.cleaning.insert(t.path.clone()) {
            return Ok(());
        }
        let args = json!({"repo_root": t.root, "path": t.path, "force": force});
        let then = move |m: &mut Ws, cx: &Ctx<Ws>, r: Result<Value, Error>| {
            m.cleaning.remove(&t.path);
            match r {
                Ok(_) => {
                    for x in &mut m.repos {
                        x.wts.retain(|w| w.path != t.path);
                    }
                    if m.views.get(&t.view).is_some_and(|v| v.sidebar) {
                        let _ = cx.navigate("workspace_removed", json!({ "wt_id": t.wt_id }));
                    }
                    cx.notify(Level::Info, &format!("清理好了：{}{}", t.name, t.left))?;
                    m.reload(cx, t.root)?;
                    m.draw(cx)
                }
                Err(e) if code(&e) == "dirty" => m.recheck(cx, t, None),
                Err(e) => {
                    cx.notify(Level::Error, &format!("{} 没清理：{}", t.name, explain(&e)))?;
                    m.reload(cx, t.root)
                }
            }
        };
        self.ask(cx, true, "remove", args, Box::new(then))
    }

    /// 有没提交的改动：看现在有多少，给人看、要人再点一次。`seen` 是人刚点了「删」的那一份，和现在一样才真删。
    fn recheck(&mut self, cx: &Ctx<Ws>, t: Target, seen: Option<Status>) -> Result<(), Error> {
        let args = json!({"worktree_path": t.path});
        let then = move |m: &mut Ws, cx: &Ctx<Ws>, r: Result<Value, Error>| {
            let now = match r {
                Ok(v) => Status::from_value(&v),
                Err(e) => return cx.notify(Level::Error, &format!("{} 没清理：看不了有哪些改动，{}", t.name, explain(&e))),
            };
            if now.changes.total() == 0 {
                return m.remove(cx, t, false);
            }
            if seen.as_ref() == Some(&now) {
                return m.remove(cx, t, true);
            }
            let text = format!(
                "{}\n{}{}。\n\n删了找不回来。想留着就先取消，提交以后再清理。",
                t.path,
                if seen.is_some() { "刚才又变了，现在是：" } else { "" },
                now.changes.text()
            );
            let title = format!("{} 有没提交的改动，连它们一起删？", t.name);
            let (view, name) = (t.view, t.name.clone());
            let then = move |m: &mut Ws, cx: &Ctx<Ws>, a| if a == Answer::Button(0) { m.recheck(cx, t, Some(now)) } else { Ok(()) };
            match cx.confirm(view, &title, &text, &["连改动一起删", "取消"], Some(0), Some(1), then) {
                Ok(_) => Ok(()),
                // 视图关了，没地方问：不删
                Err(_) => cx.notify(Level::Warn, &format!("{name} 没清理：有没提交的改动")),
            }
        };
        self.ask(cx, true, "status", args, Box::new(then))
    }

    // ---------------- 去对话插件 ----------------

    fn jump(&mut self, cx: &Ctx<Ws>, j: Jump) -> Result<(), Error> {
        let Some(dir) = jump::chat_inbox() else {
            return cx.notify(Level::Warn, "对话插件没起来，去插件管理看看");
        };
        if let Err(e) = jump::send(&dir, &j) {
            return cx.notify(Level::Error, &format!("没法请对话插件打开：{e}"));
        }
        self.jumped = Some((dir, Instant::now()));
        Ok(())
    }

    fn open(&mut self, cx: &Ctx<Ws>, key: &str) -> Result<(), Error> {
        match Key::parse(key) {
            Key::Sess(id) if self.fleet.sum(&id).is_some() => self.jump(cx, Jump::Open(id)),
            _ => Ok(()),
        }
    }

    /// 详情里的按钮。
    fn act(&mut self, cx: &Ctx<Ws>, view: u64, what: &str) -> Result<(), Error> {
        let Some(sel) = self.views.get(&view).map(|v| v.sel.clone()) else {
            return Ok(());
        };
        let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
        // 选中那一行的文件夹、工作区、仓库
        let (cwd, at) = match Key::parse(&sel) {
            Key::Sess(id) => b.find_sess(&id).map_or((String::new(), None), |x| (s(x.sm, "cwd").to_string(), x.wt)),
            Key::Wt(id) => b.find_wt(id).map_or((String::new(), None), |at| (b.wt(at).path.clone(), Some(at))),
            _ => (String::new(), None),
        };
        let wt = at.map(|at| b.wt(at).id.clone());
        let root = match Key::parse(&sel) {
            Key::Repo(r) => Some(r.to_string()),
            _ => at.map(|at| b.repos[at.0].root.clone()),
        };
        match what {
            "open" => self.open(cx, &sel),
            "chat" if !cwd.is_empty() => self.jump(cx, Jump::New { cwd }),
            "adopt" if !cwd.is_empty() => self.adopt(cx, view, &cwd),
            "clean" => wt.map_or(Ok(()), |id| self.clean(cx, view, &id)),
            "forget" => root.map_or(Ok(()), |r| self.forget(cx, &r)),
            "goto" => {
                if let (Some(id), Some(v)) = (wt, self.views.get_mut(&view)) {
                    (v.tab, v.sel) = (1, format!("w:{id}"));
                }
                self.draw(cx)
            }
            _ => Ok(()),
        }
    }
}

/// 要清理的那一个。人答确认框要好一会儿，中间列表可能变了，所以认路径不认第几个。
struct Target {
    view: u64,
    root: String,
    wt_id: String,
    path: String,
    name: String,
    /// 清理好以后补的那半句
    left: &'static str,
}

impl Ws {
    fn open_form_for_repo(&mut self, cx: &Ctx<Ws>, view: u64, root: String) -> Result<(), Error> {
        if !self.repos.iter().any(|r| r.root == root) {
            return Ok(());
        }
        if let Some(v) = self.views.get_mut(&view) {
            v.collapsed_repos.remove(&root);
            v.form = Some(Form { root, ..Form::default() });
            v.form_seq += 1;
        }
        self.draw(cx)
    }

    fn sidebar_select_wt(&mut self, cx: &Ctx<Ws>, view: u64, wt_id: &str, new_conv: bool) -> Result<(), Error> {
        let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
        let Some(at) = b.find_wt(wt_id) else { return Ok(()) };
        let w = b.wt(at);
        let payload = json!({
            "repo_root": b.repos[at.0].root,
            "wt_id": w.id,
            "cwd": w.path,
            "branch": w.name,
        });
        if let Some(v) = self.views.get_mut(&view) {
            v.active_wt = Some(w.id.clone());
            v.active_conv = None;
            v.form = None;
        }
        cx.navigate(if new_conv { "new_conv" } else { "select_workspace" }, payload)?;
        self.draw(cx)
    }

    fn sidebar_open_conv(&mut self, cx: &Ctx<Ws>, view: u64, key: &str) -> Result<(), Error> {
        let Key::Sess(id) = Key::parse(key) else { return Ok(()) };
        let b = Board::new(&self.fleet, &self.repos, &self.since, now_ms());
        let Some(x) = b.find_sess(&id) else { return Ok(()) };
        let (repo_root, wt_id, cwd, branch) = match x.wt {
            Some(at) => {
                let w = b.wt(at);
                (Some(b.repos[at.0].root.clone()), Some(w.id.clone()), w.path.clone(), Some(w.name.clone()))
            }
            None => (None, x.ext.worktree.clone(), s(x.sm, "cwd").to_string(), x.ext.branch.clone()),
        };
        let conv_full = format!("{}/{}", id.prov, id.conv);
        if let Some(v) = self.views.get_mut(&view) {
            v.active_wt = wt_id.clone();
            v.active_conv = Some(conv_full);
            v.form = None;
        }
        cx.navigate(
            "open_conv",
            json!({
                "provider": id.prov,
                "conv": id.conv,
                "repo_root": repo_root,
                "wt_id": wt_id,
                "cwd": cwd,
                "branch": branch,
                "active_agent": x.ext.backend,
            }),
        )?;
        self.draw(cx)
    }
    fn has_agents_view(&self) -> bool {
        self.views.values().any(|v| v.agents_mode)
    }

    fn acp_provider(&self) -> Option<String> {
        if self.fleet.up("finyard.acp") {
            return Some("finyard.acp".to_string());
        }
        self.fleet
            .provs
            .iter()
            .find(|(_, p)| p.up() && p.ext.provider.as_deref() == Some("acp"))
            .map(|(k, _)| k.clone())
    }

    fn sync_default_to_shell(&mut self, cx: &Ctx<Ws>, def: Option<String>, force: bool) -> Result<(), Error> {
        if !force && self.last_synced_default.as_ref() == Some(&def) {
            return Ok(());
        }
        self.last_synced_default = Some(def.clone());
        cx.navigate("default_backend_changed", json!({ "default_backend": def }))
    }

    fn apply_catalog_value(&mut self, cx: &Ctx<Ws>, val: &Value, force_sync: bool) -> Result<(), Error> {
        let snap = agents::CatalogSnap::from_value(val);
        let def = snap.default_backend.clone();
        self.agent_mgr.snap = snap;
        self.agent_mgr.loaded = true;
        self.sync_default_to_shell(cx, def, force_sync)
    }

    fn load_catalog(&mut self, cx: &Ctx<Ws>) -> Result<(), Error> {
        if self.agent_mgr.loading {
            return Ok(());
        }
        let Some(prov) = self.acp_provider() else {
            self.agent_mgr.loaded = false;
            return self.draw(cx);
        };
        self.agent_mgr.loading = true;
        cx.call_to_then(&prov, AGENT_CAP, "catalog", json!({}), move |m: &mut Ws, cx, r| {
            m.agent_mgr.loading = false;
            match r {
                Ok(v) => {
                    m.agent_mgr.err.clear();
                    m.apply_catalog_value(cx, &v, false)?;
                }
                Err(e) => {
                    m.agent_mgr.err = format!("读取代理目录失败：{}", why(&e));
                }
            }
            m.draw(cx)
        })?;
        Ok(())
    }

    fn refresh_catalog(&mut self, cx: &Ctx<Ws>, fetch_registry: bool) -> Result<(), Error> {
        if self.agent_mgr.refreshing {
            return Ok(());
        }
        let Some(prov) = self.acp_provider() else {
            self.agent_mgr.err = "finyard.acp 代理底座未运行，请前往设置检查插件状态。".into();
            return self.draw(cx);
        };
        self.agent_mgr.refreshing = true;
        self.agent_mgr.err.clear();
        self.agent_mgr.notice = if fetch_registry {
            "正在按需刷新官方 ACP 注册表…".into()
        } else {
            "正在离线重新探测登录 shell PATH…".into()
        };
        self.draw(cx)?;
        cx.call_to_then_timeout(
            &prov,
            AGENT_CAP,
            "refresh_catalog",
            json!({ "fetch_registry": fetch_registry }),
            Duration::from_secs(45),
            move |m: &mut Ws, cx, r| {
                m.agent_mgr.refreshing = false;
                match r {
                    Ok(v) => {
                        if let Some(cat) = v.get("catalog") {
                            m.apply_catalog_value(cx, cat, true)?;
                        }
                        if let Some(ferr) = v.get("fetch_error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            m.agent_mgr.notice.clear();
                            m.agent_mgr.err = format!("刷新官方 ACP 注册表失败（已保留旧缓存）：{ferr}");
                        } else {
                            m.agent_mgr.err.clear();
                            m.agent_mgr.notice = if fetch_registry {
                                "官方 ACP 注册表缓存与本机探测均已刷新。".into()
                            } else {
                                "已完成本机 PATH 探测（纯离线，未联网）。".into()
                            };
                        }
                    }
                    Err(e) => {
                        m.agent_mgr.notice.clear();
                        m.agent_mgr.err = format!("刷新代理目录失败：{}", why(&e));
                    }
                }
                m.draw(cx)
            },
        )?;
        Ok(())
    }

    fn request_install_backend(&mut self, cx: &Ctx<Ws>, view: u64, id: String, has_sha256: bool) -> Result<(), Error> {
        if id.is_empty() || self.agent_mgr.installing.contains(&id) {
            return Ok(());
        }
        if !has_sha256 {
            let title = self.agent_mgr.snap.find(&id).map(|it| it.title.clone()).unwrap_or_else(|| id.clone());
            let id_confirm = id.clone();
            cx.confirm(
                view,
                &format!("无 SHA-256 校验和，仍要安装 {title}？"),
                &format!("官方 ACP 注册表中 {title}（{id}）未提供 SHA-256 校验和，无法核验下载包完整性。\n请仅在信任来源时确认继续安装。"),
                &["仍要安装", "取消"],
                Some(0),
                Some(1),
                move |m: &mut Ws, cx, ans| {
                    if ans == Answer::Button(0) {
                        m.do_install_backend(cx, id_confirm, true)
                    } else {
                        Ok(())
                    }
                },
            )?;
            return Ok(());
        }
        self.do_install_backend(cx, id, false)
    }

    fn do_install_backend(&mut self, cx: &Ctx<Ws>, id: String, allow_unverified: bool) -> Result<(), Error> {
        let Some(prov) = self.acp_provider() else {
            self.agent_mgr.err = "finyard.acp 代理底座未运行，无法安装代理。".into();
            return self.draw(cx);
        };
        if !self.agent_mgr.installing.insert(id.clone()) {
            return Ok(());
        }
        self.agent_mgr.err.clear();
        self.agent_mgr.notice = format!("正在下载并校验安装 {id}…");
        self.draw(cx)?;
        let id_done = id.clone();
        cx.call_to_then_timeout(
            &prov,
            AGENT_CAP,
            "install_backend",
            json!({ "id": id, "allow_unverified": allow_unverified }),
            Duration::from_secs(60),
            move |m: &mut Ws, cx, r| {
                m.agent_mgr.installing.remove(&id_done);
                match r {
                    Ok(v) => {
                        if let Some(cat) = v.get("catalog") {
                            m.apply_catalog_value(cx, cat, true)?;
                        }
                        m.agent_mgr.err.clear();
                        m.agent_mgr.notice = format!("已安装代理 {id_done} 并即时热加载。");
                    }
                    Err(e) => {
                        m.agent_mgr.notice.clear();
                        m.agent_mgr.err = format!("安装 {id_done} 失败：{}", why(&e));
                    }
                }
                m.draw(cx)
            },
        )?;
        Ok(())
    }

    fn configure_backend(&mut self, cx: &Ctx<Ws>, args: Value, success_msg: String, close_form: bool) -> Result<(), Error> {
        let Some(prov) = self.acp_provider() else {
            self.agent_mgr.err = "finyard.acp 代理底座未运行，无法修改配置。".into();
            if let Some(f) = self.agent_mgr.form.as_mut() {
                f.err = self.agent_mgr.err.clone();
                f.busy = false;
            }
            return self.draw(cx);
        };
        self.agent_mgr.configuring = true;
        if close_form && let Some(f) = self.agent_mgr.form.as_mut() {
            f.busy = true;
            f.err.clear();
        }
        self.agent_mgr.err.clear();
        self.draw(cx)?;
        cx.call_to_then(&prov, AGENT_CAP, "configure_backend", args, move |m: &mut Ws, cx, r| {
            m.agent_mgr.configuring = false;
            match r {
                Ok(v) => {
                    if close_form {
                        m.agent_mgr.form = None;
                    }
                    if let Some(cat) = v.get("catalog") {
                        m.apply_catalog_value(cx, cat, true)?;
                    } else {
                        let def = v.get("default_backend").and_then(Value::as_str).map(str::to_string);
                        m.sync_default_to_shell(cx, def, true)?;
                    }
                    let cleared = v.get("cleared_default").and_then(Value::as_bool).unwrap_or(false);
                    m.agent_mgr.err.clear();
                    m.agent_mgr.notice = if cleared {
                        format!("{success_msg}（原默认代理已同步清空，请重新选择默认代理）")
                    } else {
                        success_msg
                    };
                }
                Err(e) => {
                    let msg = format!("保存代理配置失败：{}", why(&e));
                    if let Some(f) = m.agent_mgr.form.as_mut() {
                        f.busy = false;
                        f.err = msg.clone();
                    }
                    m.agent_mgr.notice.clear();
                    m.agent_mgr.err = msg;
                }
            }
            m.draw(cx)
        })?;
        Ok(())
    }

    fn submit_custom_agent(&mut self, cx: &Ctx<Ws>, a: &[Value]) -> Result<(), Error> {
        let (editing, fallback_id, existing_env_keys) = match &self.agent_mgr.form {
            Some(f) => (f.editing, f.id.clone(), f.existing_env_keys.clone()),
            None => (false, String::new(), Vec::new()),
        };
        let id_in = arg(a, 0);
        let id_raw = if id_in.trim().is_empty() && editing { fallback_id.as_str() } else { id_in };
        let name_raw = arg(a, 1);
        let cmd_raw = arg(a, 2);
        let args_raw = arg(a, 3);
        let extra_raw = arg(a, 4);
        let env_raw = arg(a, 5);

        if let Some(f) = self.agent_mgr.form.as_mut() {
            f.id = id_raw.to_string();
            f.name = name_raw.to_string();
            f.command = cmd_raw.to_string();
            f.args = args_raw.to_string();
            f.extra_args = extra_raw.to_string();
            f.env_text = env_raw.to_string();
        }

        match agents::build_upsert_args(editing, id_raw, name_raw, cmd_raw, args_raw, extra_raw, env_raw, &existing_env_keys) {
            Ok(payload) => {
                let id_clean = payload["id"].as_str().unwrap_or(id_raw).to_string();
                let msg = if editing {
                    format!("已更新自定义代理 {id_clean} 并热重载。")
                } else {
                    format!("已添加自定义代理 {id_clean} 并热重载。")
                };
                self.configure_backend(cx, payload, msg, true)
            }
            Err(err_msg) => {
                if let Some(f) = self.agent_mgr.form.as_mut() {
                    f.err = err_msg.clone();
                }
                self.agent_mgr.err = err_msg;
                self.draw(cx)
            }
        }
    }

    fn request_remove_custom(&mut self, cx: &Ctx<Ws>, view: u64, id: String) -> Result<(), Error> {
        if id.is_empty() {
            return Ok(());
        }
        let id_del = id.clone();
        cx.confirm(
            view,
            &format!("删除自定义代理 {id}？"),
            "删除后将从本地 agents.json 移除该自定义条目并即时热重载；若其为当前默认代理，默认代理会自动清空（运行中的旧会话不受影响）。",
            &["删除", "取消"],
            Some(0),
            Some(1),
            move |m: &mut Ws, cx, ans| {
                if ans == Answer::Button(0) {
                    let msg = format!("已删除自定义代理 {id_del}");
                    m.configure_backend(cx, json!({ "op": "remove_custom", "id": id_del }), msg, false)
                } else {
                    Ok(())
                }
            },
        )?;
        Ok(())
    }
}

/// 这个路径不能用：磁盘上有了（断头的符号链接也算），或者正在建。
fn taken(making: &HashSet<String>, p: &str) -> bool {
    making.contains(p) || std::fs::symlink_metadata(p).is_ok()
}

/// `host.worktree` 的错误说成人看得懂的。核心的话已经说清楚的照用。
fn explain(e: &Error) -> String {
    match (code(e), e) {
        ("branch_exists", _) => "这个分支已经有了。起点空着就会签出它".into(),
        ("busy", _) => "别的 git 操作占满了，等一会儿再试".into(),
        ("denied" | "unknown_cap", _) => "核心不让用工作区能力，去插件管理看看".into(),
        ("no_git", _) => "本机没有 git，或者版本太旧（要 2.36 以上）".into(),
        (_, Error::Timeout) => "等了一分钟没回音".into(),
        _ => why(e),
    }
}

fn arg(a: &[Value], i: usize) -> &str {
    a.get(i).and_then(Value::as_str).unwrap_or("")
}

fn main() {
    let dir = std::env::var_os("FINYARD_DATA_DIR").filter(|d| !d.is_empty()).map(PathBuf::from);
    let mut ws = Ws { dir, ..Ws::default() };
    ws.fleet.eager = PAGES;
    match ws.dir.as_deref().map_or(Ok(vec![]), repos::load) {
        Ok(roots) => ws.repos = roots.iter().map(|r| Repo::new(r)).collect(),
        Err(why) => ws.trouble = Some(why),
    }
    name_all(&mut ws.repos);
    App::new(ws)
        .on_open(|m, cx, view, _, _| {
            let mut v = View::default();
            if let Some(ctx) = cx.view_context(view) {
                v.apply_context(&ctx);
            }
            let is_agents = v.agents_mode;
            m.views.insert(view, v);
            if let Some(t) = m.trouble.take() {
                cx.notify(Level::Warn, &t)?;
            }
            fleet::start_all(m, cx)?;
            if is_agents {
                m.load_catalog(cx)?;
            } else {
                // 关着的时候没问过 git：现在补上
                m.refresh(cx)?;
            }
            m.draw(cx)
        })
        .on(HOST_CONTEXT_CB, |m, cx, view, a| {
            let mut want_catalog = false;
            if let (Some(ctx), Some(v)) = (a.first(), m.views.get_mut(&view)) {
                v.apply_context(ctx);
                if v.agents_mode && ctx.get("action").and_then(Value::as_str) == Some("refresh_view") {
                    want_catalog = true;
                }
            }
            if want_catalog {
                m.load_catalog(cx)?;
            }
            m.draw(cx)
        })
        .on("ag-refresh-local", |m, cx, _, _| m.refresh_catalog(cx, false))
        .on("ag-refresh-registry", |m, cx, _, _| m.refresh_catalog(cx, true))
        .on("ag-set-default", |m, cx, _, a| {
            let id_val = a.first().cloned().unwrap_or(Value::Null);
            let msg = match id_val.as_str() {
                Some(id) => format!("已将默认代理设为 {id}。"),
                None => "已取消默认代理。".into(),
            };
            m.configure_backend(cx, json!({ "op": "set_default", "id": id_val }), msg, false)
        })
        .on("ag-set-enabled", |m, cx, _, a| {
            let id = arg(a, 0).to_string();
            let enabled = a.get(1).and_then(Value::as_bool).unwrap_or(true);
            let msg = if enabled {
                format!("已启用代理 {id}。")
            } else {
                format!("已停用代理 {id}。")
            };
            m.configure_backend(cx, json!({ "op": "set_enabled", "id": id, "enabled": enabled }), msg, false)
        })
        .on("ag-install", |m, cx, view, a| {
            let id = arg(a, 0).to_string();
            let has_sha256 = a.get(1).and_then(Value::as_bool).unwrap_or(false);
            m.request_install_backend(cx, view, id, has_sha256)
        })
        .on("ag-form-open", |m, cx, _, _| {
            m.agent_mgr.open_add_form();
            m.draw(cx)
        })
        .on("ag-form-edit", |m, cx, _, a| {
            m.agent_mgr.open_edit_form(arg(a, 0));
            m.draw(cx)
        })
        .on("ag-form-close", |m, cx, _, _| {
            m.agent_mgr.form = None;
            m.draw(cx)
        })
        .on("ag-form-submit", |m, cx, _, a| m.submit_custom_agent(cx, a))
        .on("ag-remove-custom", |m, cx, view, a| {
            let id = arg(a, 0).to_string();
            m.request_remove_custom(cx, view, id)
        })
        .on("ag-reg-expand", |m, cx, _, a| {
            m.agent_mgr.registry_expanded = a.first().and_then(Value::as_bool).unwrap_or(!m.agent_mgr.registry_expanded);
            m.draw(cx)
        })
        .on("ag-goto-plugins", |_, cx, _, _| cx.navigate("open_settings_plugins", json!({})))
        .on("sb-toggle-repo", |m, cx, view, a| {
            let root = arg(a, 0);
            if let Some(v) = m.views.get_mut(&view)
                && !v.collapsed_repos.remove(root)
            {
                v.collapsed_repos.insert(root.to_string());
            }
            m.draw(cx)
        })
        .on("sb-toggle-wt", |m, cx, view, a| {
            let wt_id = arg(a, 0);
            if let Some(v) = m.views.get_mut(&view)
                && !v.collapsed_wts.remove(wt_id)
            {
                v.collapsed_wts.insert(wt_id.to_string());
            }
            m.draw(cx)
        })
        .on("sb-new-wt", |m, cx, view, a| m.open_form_for_repo(cx, view, arg(a, 0).to_string()))
        .on("sb-select-wt", |m, cx, view, a| m.sidebar_select_wt(cx, view, arg(a, 0), false))
        .on("sb-new-conv", |m, cx, view, a| m.sidebar_select_wt(cx, view, arg(a, 0), true))
        .on("sb-open-conv", |m, cx, view, a| m.sidebar_open_conv(cx, view, arg(a, 0)))
        .on("sb-clean-wt", |m, cx, view, a| m.clean(cx, view, arg(a, 0)))
        .on("sb-forget-repo", |m, cx, _, a| m.forget(cx, arg(a, 0)))
        .on_close(|m, _, view| {
            m.views.remove(&view);
            Ok(())
        })
        .on_peer(|m, cx, p| {
            match m.fleet.peer(p) {
                None => return Ok(()),
                Some(Moved::Fresh) => fleet::start(m, cx, &p.id)?,
                Some(Moved::Lost | Moved::Same) => {}
            }
            m.fleet_changed(cx)
        })
        .on_sub_event(|m, cx, sub, name, data| {
            if m.fleet.event(sub, name, data).is_some() {
                m.fleet_changed(cx)
            } else {
                Ok(())
            }
        })
        .on_unsub(|m, cx, sub, reason| if m.fleet.unsub(sub, reason).is_some() { m.changed(cx) } else { Ok(()) })
        .on("show", |m, cx, view, a| {
            let tab = a.first().and_then(Value::as_i64).unwrap_or(0);
            if let Some(v) = m.views.get_mut(&view) {
                (v.tab, v.form) = (tab.clamp(0, 1), None);
            }
            m.draw(cx)
        })
        .on("select", |m, cx, view, a| {
            if let Some(v) = m.views.get_mut(&view) {
                (v.sel, v.form) = (arg(a, 0).into(), None);
            }
            m.draw(cx)
        })
        .on("open", |m, cx, _, a| m.open(cx, arg(a, 0)))
        .on("act", |m, cx, view, a| m.act(cx, view, arg(a, 0)))
        // 详情里列的会话：点了在总览里选中它
        .on("find", |m, cx, view, a| {
            if let (Key::Sess(_), Some(v)) = (Key::parse(arg(a, 0)), m.views.get_mut(&view)) {
                (v.tab, v.sel, v.form) = (0, arg(a, 0).into(), None);
            }
            m.draw(cx)
        })
        .on("refresh", |m, cx, _, _| m.refresh(cx))
        .on("add-repo", |m, cx, view, _| {
            let start = m
                .repos
                .last()
                .and_then(|r| Path::new(&r.root).parent())
                .map(|p| p.to_string_lossy().into_owned());
            cx.pick_folder(view, "选一个本地 git 仓库", start.as_deref(), move |m: &mut Ws, cx, r| match r {
                Ok(path) => m.adopt(cx, view, &path),
                Err(why) => {
                    if why != "cancel" {
                        eprintln!("选择框没弹：{why}");
                    }
                    Ok(())
                }
            })?;
            Ok(())
        })
        .on("form-open", |m, cx, view, _| m.form(cx, view))
        .on("form-close", |m, cx, view, _| {
            if let Some(v) = m.views.get_mut(&view) {
                v.form = None;
            }
            m.draw(cx)
        })
        .on("form-repo", |m, cx, view, a| {
            let root = arg(a, 0);
            if m.repos.iter().any(|r| r.root == root)
                && let Some(f) = m.views.get_mut(&view).and_then(|v| v.form.as_mut()).filter(|f| !f.busy)
            {
                (f.root, f.err) = (root.into(), String::new());
            }
            m.draw(cx)
        })
        .on("form-edit", |m, cx, view, a| {
            if let Some(f) = m.views.get_mut(&view).and_then(|v| v.form.as_mut()).filter(|f| !f.busy) {
                (f.branch, f.err) = (arg(a, 0).into(), String::new());
            }
            m.draw(cx)
        })
        .on("create", |m, cx, view, a| {
            let chat = a.get(2).and_then(Value::as_bool).unwrap_or(false);
            m.create(cx, view, arg(a, 0), arg(a, 1), chat)
        })
        .every(Duration::from_secs(1), fleet::tick)
        .every(TICK, |m, cx| m.tick(cx))
        .run();
}
