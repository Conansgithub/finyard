//! 分区树（E1）、`layout.json` 持久化（E2）与后台原子落盘线程。
//!
//! 二叉树：叶子是分区，节点是「左右切或上下切 + 比例」。坐标都是逻辑像素。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use finyard_core::home;
use finyard_core::log::log;
use serde_json::{Value, json};

/// 分区的最小尺寸（E1）。放着插件的分区，拖分隔线时再和清单里的取大的。
pub const MIN_W: f32 = 160.0;
pub const MIN_H: f32 = 100.0;

/// 插件管理的 `id`（E10）。
pub const MANAGER: &str = "finyard.manager";

fn fixed_min(_: u64) -> (f32, f32) {
    (MIN_W, MIN_H)
}

/// 读 `layout.json` 时分区编号最大这么多。界面里编号是 `i32`；留出一大截给之后新开的分区（每开一块加 1）。
pub const MAX_PANE_ID: u64 = 1 << 30;

/// 读 `layout.json` 时树最多这么深，防止坏文件把栈撑爆。
const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Leaf(u64),
    /// `lr`：左右排（分隔线是竖的）；`ratio`：前一块占去掉分隔线后的多少。
    Split {
        lr: bool,
        ratio: f32,
        first: Box<Node>,
        second: Box<Node>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Divider {
    pub rect: Rect,
    /// 竖线（左右切出来的）。
    pub lr: bool,
}

impl Node {
    pub fn leaves(&self) -> Vec<u64> {
        let mut out = vec![];
        self.walk(&mut |id| out.push(id));
        out
    }

    fn walk(&self, f: &mut impl FnMut(u64)) {
        match self {
            Node::Leaf(id) => f(*id),
            Node::Split { first, second, .. } => {
                first.walk(f);
                second.walk(f);
            }
        }
    }

    /// 这棵子树里每块都不小于最小尺寸（`leaf` 给每块的）时，它至少要多宽、多高。
    fn min_size(&self, gap: f32, leaf: &dyn Fn(u64) -> (f32, f32)) -> (f32, f32) {
        match self {
            Node::Leaf(id) => leaf(*id),
            Node::Split { lr, first, second, .. } => {
                let (a, b) = (first.min_size(gap, leaf), second.min_size(gap, leaf));
                if *lr {
                    (a.0 + gap + b.0, a.1.max(b.1))
                } else {
                    (a.0.max(b.0), a.1 + gap + b.1)
                }
            }
        }
    }

    /// 每块的矩形和每条分隔线（分隔线按先序编号，`drag` 用同样的编号）。
    pub fn arrange(&self, area: Rect, gap: f32) -> (Vec<(u64, Rect)>, Vec<Divider>) {
        let (mut panes, mut dividers) = (vec![], vec![]);
        self.arrange_into(area, gap, &mut panes, &mut dividers);
        (panes, dividers)
    }

    fn arrange_into(&self, r: Rect, gap: f32, panes: &mut Vec<(u64, Rect)>, dividers: &mut Vec<Divider>) {
        match self {
            Node::Leaf(id) => panes.push((*id, r)),
            Node::Split { lr, ratio, first, second } => {
                let (amin, bmin) = mins(first, second, *lr, gap, &fixed_min);
                let (a, line, b) = cut(r, gap, *lr, *ratio, amin, bmin);
                dividers.push(Divider { rect: line, lr: *lr });
                first.arrange_into(a, gap, panes, dividers);
                second.arrange_into(b, gap, panes, dividers);
            }
        }
    }

    /// `target` 这块切开后两半都不小于最小尺寸才行。
    pub fn can_split(&self, area: Rect, gap: f32, target: u64, lr: bool) -> bool {
        let (panes, _) = self.arrange(area, gap);
        panes
            .iter()
            .any(|(id, r)| *id == target && if lr { r.w >= 2.0 * MIN_W + gap } else { r.h >= 2.0 * MIN_H + gap })
    }

    /// 把 `target` 切成两半，新的一块 `new` 在右边或下面。找不到返回 false。
    pub fn split(&mut self, target: u64, new: u64, lr: bool) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split {
                    lr,
                    ratio: 0.5,
                    first: Box::new(Node::Leaf(target)),
                    second: Box::new(Node::Leaf(new)),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { first, second, .. } => first.split(target, new, lr) || second.split(target, new, lr),
        }
    }

    /// 去掉一块，同级的那部分占满原来的地方。返回接过地方的第一块；找不到、或只剩这一块时返回 `None`。
    pub fn remove(&mut self, target: u64) -> Option<u64> {
        let Node::Split { first, second, .. } = self else { return None };
        let keep = if **first == Node::Leaf(target) {
            std::mem::replace(&mut **second, Node::Leaf(0))
        } else if **second == Node::Leaf(target) {
            std::mem::replace(&mut **first, Node::Leaf(0))
        } else {
            return first.remove(target).or_else(|| second.remove(target));
        };
        *self = keep;
        self.leaves().first().copied()
    }

    /// 把第 `index` 条分隔线的中线拖到 `pos`（竖线是 x，横线是 y）。
    /// 拖到会让某一边小于最小尺寸时停住。找不到这条线返回 false。
    /// `leaf` 给每块的最小尺寸：放着插件的是清单里的和 160×100 取大的（E1）。
    pub fn drag(&mut self, area: Rect, gap: f32, index: usize, pos: f32, leaf: &dyn Fn(u64) -> (f32, f32)) -> bool {
        self.drag_into(area, gap, index, pos, &mut 0, leaf)
    }

    fn drag_into(&mut self, r: Rect, gap: f32, index: usize, pos: f32, seen: &mut usize, leaf: &dyn Fn(u64) -> (f32, f32)) -> bool {
        let Node::Split { lr, ratio, first, second } = self else { return false };
        if *seen == index {
            let (amin, bmin) = mins(first, second, *lr, gap, leaf);
            let (start, len) = if *lr { (r.x, r.w) } else { (r.y, r.h) };
            let room = len - gap;
            // 两边都留不够最小尺寸：不动。
            if room >= amin + bmin {
                let a = (pos - start - gap / 2.0).round().clamp(amin, room - bmin);
                *ratio = a / room;
            }
            return true;
        }
        *seen += 1;
        // 往下找时每块的位置要和排出来的一样，所以这里用排版的那个最小尺寸
        let (amin, bmin) = mins(first, second, *lr, gap, &fixed_min);
        let (a, _, b) = cut(r, gap, *lr, *ratio, amin, bmin);
        first.drag_into(a, gap, index, pos, seen, leaf) || second.drag_into(b, gap, index, pos, seen, leaf)
    }

    pub fn to_json(&self) -> Value {
        match self {
            Node::Leaf(id) => json!({ "pane": id }),
            Node::Split { lr, ratio, first, second } => json!({
                "split": if *lr { "lr" } else { "tb" },
                "ratio": ratio,
                "first": first.to_json(),
                "second": second.to_json(),
            }),
        }
    }

    pub fn from_json(v: &Value) -> Result<Node, String> {
        let node = Self::parse(v, 0)?;
        let mut ids = node.leaves();
        ids.sort_unstable();
        if ids.windows(2).any(|w| w[0] == w[1]) {
            return Err("分区编号重复".into());
        }
        Ok(node)
    }

    fn parse(v: &Value, depth: usize) -> Result<Node, String> {
        if depth > MAX_DEPTH {
            return Err("树太深".into());
        }
        if let Some(id) = v.get("pane") {
            return id.as_u64().map(Node::Leaf).ok_or_else(|| format!("分区编号不对：{id}"));
        }
        let lr = match v.get("split").and_then(Value::as_str) {
            Some("lr") => true,
            Some("tb") => false,
            _ => return Err(format!("节点不认识：{v}")),
        };
        let ratio = v.get("ratio").and_then(Value::as_f64).ok_or("缺 ratio")? as f32;
        if !(ratio > 0.0 && ratio < 1.0) {
            return Err(format!("ratio 不在 0 到 1 之间：{ratio}"));
        }
        let child = |k: &str| v.get(k).ok_or_else(|| format!("缺 {k}")).and_then(|c| Self::parse(c, depth + 1));
        Ok(Node::Split {
            lr,
            ratio,
            first: Box::new(child("first")?),
            second: Box::new(child("second")?),
        })
    }
}

/// 两边各自至少要多长（沿切的方向）。
fn mins(first: &Node, second: &Node, lr: bool, gap: f32, leaf: &dyn Fn(u64) -> (f32, f32)) -> (f32, f32) {
    let pick = |s: (f32, f32)| if lr { s.0 } else { s.1 };
    (pick(first.min_size(gap, leaf)), pick(second.min_size(gap, leaf)))
}

/// 按比例切开，中间留分隔线。地方够时两边都不小于各自子树的最小尺寸
/// （窗口变小、上一级拖动后也一样）；地方不够就按比例挤。
fn cut(r: Rect, gap: f32, lr: bool, ratio: f32, amin: f32, bmin: f32) -> (Rect, Rect, Rect) {
    let room = ((if lr { r.w } else { r.h }) - gap).max(0.0);
    let mut a = (room * ratio).round();
    if room >= amin + bmin {
        a = a.clamp(amin, room - bmin);
    }
    let a = a.clamp(0.0, room);
    let b = room - a;
    if lr {
        (Rect { w: a, ..r }, Rect { x: r.x + a, w: gap, ..r }, Rect { x: r.x + a + gap, w: b, ..r })
    } else {
        (Rect { h: a, ..r }, Rect { y: r.y + a, h: gap, ..r }, Rect { y: r.y + a + gap, h: b, ..r })
    }
}

/// 新的布局号：8 个小写字母、数字，随机。不是密钥，用标准库每个进程随机的哈希种子加时间。
pub fn new_layout_id() -> String {
    use std::hash::BuildHasher;
    let mut n = std::hash::RandomState::new().hash_one(std::time::SystemTime::now());
    (0..8)
        .map(|_| {
            let c = b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize];
            n /= 36;
            c as char
        })
        .collect()
}

pub fn valid_layout_id(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// 切出新分区（或关了最后一块、补一块空的）用的号：`max(next, 现有最大号 + 1)`。
/// 超过 [`MAX_PANE_ID`] 就是号用完了，返回 `None`。
pub fn alloc_pane(next: u64, tree: &Node) -> Option<u64> {
    let after = tree.leaves().iter().max().map_or(Some(0), |m| m.checked_add(1))?;
    Some(next.max(after)).filter(|n| *n <= MAX_PANE_ID)
}

/// `layout.json` 的内容。`panes` 里存的是插件 `id`，不存视图编号（E2）；空分区是 `{"plugin":null}`。
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub window: (f32, f32),
    pub tree: Node,
    pub focused: u64,
    /// 放着插件的分区：分区编号 → 插件 id
    pub panes: BTreeMap<u64, String>,
    /// 布局号：新建布局时随机生成，`view_open` 带的分区号是「布局号-分区号」
    pub id: String,
    /// 下一块新分区至少用这个号，只增不减（关掉的分区的号不再用）。最大 `MAX_PANE_ID + 1`（号用完了）
    pub next_pane: u64,
}

impl Default for Saved {
    /// 一块空分区。第一次打开、存坏了时放插件管理，见 [`default_layout`]。
    fn default() -> Self {
        Saved {
            window: (1200.0, 800.0),
            tree: Node::Leaf(0),
            focused: 0,
            panes: Default::default(),
            id: new_layout_id(),
            next_pane: 1,
        }
    }
}

impl Saved {
    pub fn to_json(&self) -> Value {
        let panes: serde_json::Map<String, Value> = self
            .tree
            .leaves()
            .iter()
            .map(|id| (id.to_string(), json!({ "plugin": self.panes.get(id) })))
            .collect();
        json!({
            "version": 1,
            "id": self.id,
            "next_pane": self.next_pane,
            "window": { "w": self.window.0, "h": self.window.1 },
            "tree": self.tree.to_json(),
            "panes": panes,
            "focused": self.focused,
        })
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Saved, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("读不出来：{e}"))?;
        if v.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(format!("版本不认识：{}", v.get("version").unwrap_or(&Value::Null)));
        }
        let tree = Node::from_json(v.get("tree").ok_or("缺 tree")?)?;
        let leaves = tree.leaves();
        // 界面里的分区编号是 32 位的，大的会被截成别的号，两块分区变成同一块
        if let Some(id) = leaves.iter().find(|id| **id > MAX_PANE_ID) {
            return Err(format!("分区编号 {id} 太大，最大 {MAX_PANE_ID}"));
        }
        let panes = v.get("panes").and_then(Value::as_object).ok_or("缺 panes")?;
        if panes.len() != leaves.len() || !leaves.iter().all(|id| panes.contains_key(&id.to_string())) {
            return Err("panes 和 tree 里的分区对不上".into());
        }
        let mut plugins = BTreeMap::new();
        for id in &leaves {
            match panes[&id.to_string()].get("plugin") {
                None | Some(Value::Null) => {}
                Some(Value::String(p)) if finyard_core::theme::valid_id(p) => {
                    plugins.insert(*id, p.clone());
                }
                Some(p) => return Err(format!("分区 {id} 的插件写得不对：{p}")),
            }
        }
        let focused = v.get("focused").and_then(Value::as_u64).ok_or("缺 focused")?;
        if !leaves.contains(&focused) {
            return Err(format!("选中的分区 {focused} 不在树里"));
        }
        let dim = |k: &str| {
            v.get("window")
                .and_then(|w| w.get(k))
                .and_then(Value::as_f64)
                .filter(|n| (100.0..=20000.0).contains(n))
        };
        let window = (dim("w").ok_or("window.w 不对")? as f32, dim("h").ok_or("window.h 不对")? as f32);
        // 加的两项：旧文件没有，补上，不算坏
        let id = match v.get("id") {
            None => new_layout_id(),
            Some(Value::String(s)) if valid_layout_id(s) => s.clone(),
            Some(x) => return Err(format!("布局号写得不对：{x}")),
        };
        let after = leaves.iter().max().map_or(0, |m| m + 1);
        let next_pane = match v.get("next_pane") {
            None => after,
            Some(n) => match n.as_u64() {
                Some(n) if n <= MAX_PANE_ID + 1 => n.max(after),
                _ => return Err(format!("next_pane 不对：{n}，最大 {}", MAX_PANE_ID + 1)),
            },
        };
        Ok(Saved {
            window,
            tree,
            focused,
            panes: plugins,
            id,
            next_pane,
        })
    }
}

/// 默认排法（E2）：一块分区，放插件管理。`--no-builtin`、内置插件里找不到插件管理：一块空分区。
pub fn default_layout(builtin: Option<&Path>) -> Saved {
    let mut s = Saved::default();
    let has = builtin.and_then(|b| std::fs::read_dir(b).ok()).is_some_and(|rd| {
        rd.flatten()
            .any(|e| finyard_core::manifest::read(&e.path()).is_ok_and(|m| m.is_some_and(|m| m.id == MANAGER)))
    });
    if has {
        s.panes.insert(0, MANAGER.to_string());
    }
    s
}

/// 读 `layout.json` 的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutLoad {
    pub saved: Saved,
    /// 读不出来或坏了时要弹的通知文案。
    pub notice: Option<String>,
    /// 改名留底也失败：这次运行不覆盖原文件。
    pub stuck: bool,
}

/// 读排法。没有 `layout.json`（第一次打开）、读不出来、坏了，都用 `default`（E2）。
/// 读不出来、坏了：原文件改名留底，返回通知文案；改名也失败：`stuck = true`，这次运行不存排法。
pub fn load_layout_with_status(root: &Path, default: Saved) -> LayoutLoad {
    let path = root.join("layout.json");
    match home::load_or_set_aside(&path, Saved::from_slice) {
        Ok(Some(saved)) => LayoutLoad {
            saved,
            notice: None,
            stuck: false,
        },
        Ok(None) => LayoutLoad {
            saved: default,
            notice: None,
            stuck: false,
        },
        Err(home::SetAside::Moved(bad)) => LayoutLoad {
            saved: default,
            notice: Some(format!("排法文件 layout.json 读不出来，原文件改名为 {}。这次用默认排法。", bad.display())),
            stuck: false,
        },
        Err(home::SetAside::Stuck(why)) => LayoutLoad {
            saved: default,
            notice: Some(format!(
                "排法文件 {} 读不出来，也没能改名留底（{why}）。这次用默认排法，这次运行不存排法。",
                path.display()
            )),
            stuck: true,
        },
    }
}

/// 测试用：存排法的线程每次写之前先睡这么多毫秒（装成磁盘慢）。
#[cfg(any(test, feature = "test-hooks"))]
pub static SAVE_SLOW_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

enum SaveMsg {
    Write(PathBuf, Vec<u8>),
    Flush(std::sync::mpsc::Sender<()>),
}

/// 存排法的后台线程：写临时文件、落盘（`sync_all`）、改名可能要等磁盘几百毫秒，不放在界面线程上。
/// 界面线程只生成要写的字节交过来；这边按先后写，排着好几份时只写最后一份（最后一份一定写进去）。
pub struct Saver {
    tx: std::sync::mpsc::Sender<SaveMsg>,
}

impl Saver {
    pub fn start() -> Saver {
        let (tx, rx) = std::sync::mpsc::channel::<SaveMsg>();
        let run = move || {
            while let Ok(m) = rx.recv() {
                let (mut last, mut acks) = (None, vec![]);
                for m in std::iter::once(m).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                    match m {
                        SaveMsg::Write(p, b) => last = Some((p, b)),
                        SaveMsg::Flush(t) => acks.push(t),
                    }
                }
                if let Some((p, b)) = last {
                    #[cfg(any(test, feature = "test-hooks"))]
                    {
                        let ms = SAVE_SLOW_MS.load(std::sync::atomic::Ordering::Relaxed);
                        if ms > 0 {
                            std::thread::sleep(Duration::from_millis(ms));
                        }
                    }
                    if let Err(e) = home::write_atomic(&p, &b) {
                        log(&format!("存 {} 失败：{e}", p.display()));
                    }
                }
                for t in acks {
                    let _ = t.send(());
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name("finyard-save".into()).spawn(run) {
            log(&format!("存排法的线程起不来，这次运行不存排法：{e}"));
        }
        Saver { tx }
    }

    pub fn save(&self, path: PathBuf, bytes: Vec<u8>) {
        let _ = self.tx.send(SaveMsg::Write(path, bytes));
    }

    /// 等之前交过来的都写完，最多等 `timeout`。写完了返回 true。
    pub fn flush(&self, timeout: Duration) -> bool {
        let (t, r) = std::sync::mpsc::channel();
        self.tx.send(SaveMsg::Flush(t)).is_ok() && r.recv_timeout(timeout).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: f32 = 4.0;
    const AREA: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 804.0,
        h: 404.0,
    };

    fn rect(n: &Node, id: u64) -> Rect {
        n.arrange(AREA, GAP).0.into_iter().find(|(p, _)| *p == id).unwrap().1
    }

    /// 0 在左；右边上 1、下 2。
    fn three() -> Node {
        let mut n = Node::Leaf(0);
        assert!(n.split(0, 1, true));
        assert!(n.split(1, 2, false));
        n
    }

    #[test]
    fn split_tiles_the_area() {
        let n = three();
        assert_eq!(n.leaves(), [0, 1, 2]);
        assert_eq!(
            rect(&n, 0),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 400.0,
                h: 404.0
            }
        );
        assert_eq!(
            rect(&n, 1),
            Rect {
                x: 404.0,
                y: 0.0,
                w: 400.0,
                h: 200.0
            }
        );
        assert_eq!(
            rect(&n, 2),
            Rect {
                x: 404.0,
                y: 204.0,
                w: 400.0,
                h: 200.0
            }
        );
        let (_, d) = n.arrange(AREA, GAP);
        assert_eq!(d.len(), 2);
        assert_eq!(
            d[0],
            Divider {
                rect: Rect {
                    x: 400.0,
                    y: 0.0,
                    w: GAP,
                    h: 404.0
                },
                lr: true
            }
        );
        assert_eq!(
            d[1],
            Divider {
                rect: Rect {
                    x: 404.0,
                    y: 200.0,
                    w: 400.0,
                    h: GAP
                },
                lr: false
            }
        );
        assert!(!n.clone().split(9, 10, true), "不存在的一块不能切");
    }

    #[test]
    fn split_refuses_below_minimum() {
        let one = Node::Leaf(0);
        assert!(one.can_split(Rect { w: 2.0 * MIN_W + GAP, ..AREA }, GAP, 0, true));
        assert!(!one.can_split(
            Rect {
                w: 2.0 * MIN_W + GAP - 1.0,
                ..AREA
            },
            GAP,
            0,
            true
        ));
        assert!(one.can_split(Rect { h: 2.0 * MIN_H + GAP, ..AREA }, GAP, 0, false));
        assert!(!one.can_split(
            Rect {
                h: 2.0 * MIN_H + GAP - 1.0,
                ..AREA
            },
            GAP,
            0,
            false
        ));
        assert!(!three().can_split(AREA, GAP, 9, true));
        // 右边两块各 400×200：还能左右切，不能上下切。
        assert!(three().can_split(AREA, GAP, 1, true));
        assert!(!three().can_split(AREA, GAP, 1, false));
    }

    #[test]
    fn close_gives_space_to_sibling() {
        let mut n = three();
        assert_eq!(n.remove(1), Some(2));
        assert_eq!(
            rect(&n, 2),
            Rect {
                x: 404.0,
                y: 0.0,
                w: 400.0,
                h: 404.0
            }
        );
        assert_eq!(n.remove(0), Some(2));
        assert_eq!(n, Node::Leaf(2));
        assert_eq!(n.remove(2), None, "最后一块不能去掉");
        assert_eq!(three().remove(7), None);
    }

    #[test]
    fn drag_moves_and_stops_at_minimum() {
        let mut n = three();
        assert!(n.drag(AREA, GAP, 0, 252.0, &fixed_min));
        assert_eq!(rect(&n, 0).w, 250.0);
        assert_eq!(rect(&n, 1).w, 550.0);
        n.drag(AREA, GAP, 1, 152.0, &fixed_min);
        assert_eq!(rect(&n, 1).h, 150.0);
        assert_eq!(rect(&n, 2).h, 250.0);
        // 拖出边界：停在最小尺寸。
        n.drag(AREA, GAP, 0, -50.0, &fixed_min);
        assert_eq!(rect(&n, 0).w, MIN_W);
        n.drag(AREA, GAP, 0, 5000.0, &fixed_min);
        assert_eq!(rect(&n, 1).w, MIN_W);
        n.drag(AREA, GAP, 1, 0.0, &fixed_min);
        assert_eq!(rect(&n, 1).h, MIN_H);
        assert!(!n.drag(AREA, GAP, 5, 0.0, &fixed_min), "没有这条线");
    }

    #[test]
    fn drag_stops_at_the_larger_per_pane_minimum() {
        // 1 这块（右上）清单要 300×150；别的还是 160×100
        let leaf = |id: u64| if id == 1 { (300.0, 150.0) } else { (MIN_W, MIN_H) };
        let mut n = three();
        n.drag(AREA, GAP, 0, 5000.0, &leaf);
        assert_eq!(rect(&n, 1).w, 300.0, "右边该停在清单的最小宽度");
        n.drag(AREA, GAP, 0, -50.0, &leaf);
        assert_eq!(rect(&n, 0).w, MIN_W);
        n.drag(AREA, GAP, 1, 0.0, &leaf);
        assert_eq!(rect(&n, 1).h, 150.0, "上面那块该停在清单的最小高度");
        n.drag(AREA, GAP, 1, 5000.0, &leaf);
        assert_eq!(rect(&n, 2).h, MIN_H);
        // 清单写得比 160×100 还小的，由调用方取大的；这里两边都留不够时不动
        let before = n.clone();
        n.drag(AREA, GAP, 1, 100.0, &|_| (100.0, 300.0));
        assert_eq!(n, before, "两边加起来放不下时不该动");
    }

    #[test]
    fn nested_minimum_holds_when_parent_moves() {
        // 左边一块，右边再左右切成两块：右边整体至少 2×160+4。
        let mut n = Node::Leaf(0);
        n.split(0, 1, true);
        n.split(1, 2, true);
        n.drag(AREA, GAP, 0, 5000.0, &fixed_min);
        let (panes, _) = n.arrange(AREA, GAP);
        assert!(panes.iter().all(|(_, r)| r.w >= MIN_W), "{panes:?}");
        assert_eq!(rect(&n, 0).w, 804.0 - GAP - (2.0 * MIN_W + GAP));
        // 窗口变窄：比例不变，但每块仍不小于最小尺寸。
        let narrow = Rect {
            w: 3.0 * MIN_W + 2.0 * GAP,
            ..AREA
        };
        let mut m = Node::Leaf(0);
        m.split(0, 1, true);
        m.split(1, 2, true);
        if let Node::Split { ratio, .. } = &mut m {
            *ratio = 0.9;
        }
        let (panes, _) = m.arrange(narrow, GAP);
        assert!(panes.iter().all(|(_, r)| r.w >= MIN_W), "{panes:?}");
    }

    #[test]
    fn json_roundtrip_and_rejects_bad() {
        let mut n = three();
        n.drag(AREA, GAP, 0, 300.0, &fixed_min);
        let s = Saved {
            window: (1000.0, 700.0),
            tree: n,
            focused: 2,
            panes: [(2, "test.a".to_string())].into(),
            id: "k7q2ab90".into(),
            next_pane: 7,
        };
        let bytes = serde_json::to_vec(&s.to_json()).unwrap();
        assert_eq!(Saved::from_slice(&bytes).unwrap(), s);
        for bad in [
            "",
            "{",
            r#"{"version":2}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"pane":1},"panes":{"1":{}},"focused":2}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"split":"lr","ratio":0.5,"first":{"pane":1},"second":{"pane":1}},"panes":{"1":{}},"focused":1}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"split":"lr","ratio":1.5,"first":{"pane":1},"second":{"pane":2}},"panes":{"1":{},"2":{}},"focused":1}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"split":"xx","ratio":0.5,"first":{"pane":1},"second":{"pane":2}},"panes":{"1":{},"2":{}},"focused":1}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"pane":1},"panes":{"1":{},"3":{}},"focused":1}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"pane":1},"panes":{"1":{"plugin":".x"}},"focused":1}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"pane":1},"panes":{"1":{"plugin":3}},"focused":1}"#,
            // 编号 2^40、2^32 超出界面的 32 位
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"pane":1099511627776},"panes":{"1099511627776":{}},"focused":1099511627776}"#,
            r#"{"version":1,"window":{"w":800,"h":600},"tree":{"split":"lr","ratio":0.5,"first":{"pane":0},"second":{"pane":4294967296}},"panes":{"0":{},"4294967296":{}},"focused":0}"#,
        ] {
            assert!(Saved::from_slice(bad.as_bytes()).is_err(), "{bad}");
        }
        // 上限本身可以；旧文件（没有布局号、next_pane）补出来的 next_pane 是 MAX_PANE_ID + 1，号用完了
        let top =
            format!(r#"{{"version":1,"window":{{"w":800,"h":600}},"tree":{{"pane":{MAX_PANE_ID}}},"panes":{{"{MAX_PANE_ID}":{{}}}},"focused":{MAX_PANE_ID}}}"#);
        let t = Saved::from_slice(top.as_bytes()).unwrap();
        assert_eq!(t.next_pane, MAX_PANE_ID + 1);
        assert!(valid_layout_id(&t.id), "补上的布局号：{}", t.id);
        assert_eq!(alloc_pane(t.next_pane, &t.tree), None, "号用完了还给号");
        // 号用完了也存得下、读得回来
        assert_eq!(Saved::from_slice(&serde_json::to_vec(&t.to_json()).unwrap()).unwrap(), t);
        // 加的两项写错了算坏；next_pane 比现有的小，按现有最大号加一
        let old = r#"{"version":1,"window":{"w":800,"h":600},"tree":{"split":"lr","ratio":0.5,"first":{"pane":0},"second":{"pane":5}},"panes":{"0":{},"5":{}},"focused":0"#;
        for bad in [
            format!(r#"{old},"id":"short"}}"#),
            format!(r#"{old},"id":7}}"#),
            format!(r#"{old},"id":"ABCDEFGH"}}"#),
            format!(r#"{old},"next_pane":{}}}"#, MAX_PANE_ID + 2),
            format!(r#"{old},"next_pane":-1}}"#),
        ] {
            assert!(Saved::from_slice(bad.as_bytes()).is_err(), "{bad}");
        }
        let o = Saved::from_slice(format!("{old}}}").as_bytes()).unwrap();
        assert_eq!(o.next_pane, 6);
        let o = Saved::from_slice(format!(r#"{old},"id":"abcd1234","next_pane":2}}"#).as_bytes()).unwrap();
        assert_eq!((o.id.as_str(), o.next_pane), ("abcd1234", 6));
        assert_eq!(alloc_pane(9, &o.tree), Some(9));
        assert_eq!(alloc_pane(3, &o.tree), Some(6));
        assert_ne!(new_layout_id(), new_layout_id());
        let mut deep = r#"{"pane":0}"#.to_string();
        for i in 1..100 {
            deep = format!(r#"{{"split":"lr","ratio":0.5,"first":{deep},"second":{{"pane":{i}}}}}"#);
        }
        assert!(Node::from_json(&serde_json::from_str(&deep).unwrap()).is_err());
    }

    #[test]
    fn load_and_saver_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fy-shell-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 不存在时返回默认排法
        let def = Saved::default();
        let res = load_layout_with_status(&dir, def.clone());
        assert_eq!(res.saved, def);
        assert!(res.notice.is_none() && !res.stuck);

        // 后台 Saver 合并连续写入并落盘最后一份
        let saver = Saver::start();
        let path = dir.join("layout.json");
        let mut s1 = def.clone();
        s1.focused = 0;
        let mut s2 = def.clone();
        s2.tree.split(0, 1, true);
        s2.focused = 1;
        s2.next_pane = 2;
        saver.save(path.clone(), serde_json::to_vec(&s1.to_json()).unwrap());
        saver.save(path.clone(), serde_json::to_vec(&s2.to_json()).unwrap());
        assert!(saver.flush(Duration::from_secs(2)));
        let loaded = load_layout_with_status(&dir, def.clone());
        assert_eq!(loaded.saved, s2);
        assert!(loaded.notice.is_none());

        // 损坏文件改名留底并返回提示文案
        std::fs::write(&path, b"{bad json").unwrap();
        let bad = load_layout_with_status(&dir, def.clone());
        assert_eq!(bad.saved, def);
        assert!(bad.notice.as_deref().is_some_and(|s| s.contains("改名为")));
        assert!(!bad.stuck);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
