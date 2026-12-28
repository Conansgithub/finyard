//! 声明式界面的 GUI 无关状态机：离树草稿缓存（32 条）、`seq`/`offer` 防覆盖同步、列表滚位、
//! 画布光标状态（`PenState`）、焦点保存/恢复（确认框）以及消息流（`Feed`）增量管理。
//!
//! 本模块不依赖任何 GUI 控件类型，供 GPUI 壳层直接驱动全部声明式插件并共享光标校验与配额常量。

use std::collections::{HashMap, HashSet};

use finyard_core::decl::{self, Action, Kind, Node, Problem};
use finyard_core::proto::ListOp;
use serde_json::{Map, Value as J};

/// 已经不在树里的输入框、列表，最多替它们留多少份打过的字、滚到哪。再多就丢最早的。
pub const KEPT: usize = 32;
/// 画布光标最高多少，与 `canvas::MAX_DIM` 一致。
pub const MAX_CURSOR_H: i32 = 16384;

/// 输入框的离树草稿状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftState {
    pub text: String,
    pub seq: i32,
    /// 看过的最后一个 `offer` 的号
    pub offer: Option<i32>,
    /// 主程序换过几次字：换了 `seq` 或被事件拿走
    pub loads: i32,
    /// `offer` 放进去的次数（不动焦点）
    pub fills: i32,
}

/// 声明式画布的光标与悬停移动状态（随每帧 `set` 更新）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PenState {
    pub x: i32,
    pub y: i32,
    pub h: i32,
    pub motion: bool,
}

impl Default for PenState {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            h: 16,
            motion: false,
        }
    }
}

impl PenState {
    /// 校验并应用随画布帧发来的 `set` 字段（`cursor-x`/`cursor-y`/`cursor-h`/`motion`）。
    /// 任意字段名不认识或类型不对时返回 `None`，调用方整帧拒收。
    pub fn apply_set(&self, set: &Map<String, J>) -> Option<PenState> {
        let mut p = *self;
        for (k, v) in set {
            let int = v.as_i64().and_then(|n| i32::try_from(n).ok());
            match (k.as_str(), int, v.as_bool()) {
                ("cursor-x", Some(n), _) => p.x = n,
                ("cursor-y", Some(n), _) => p.y = n,
                ("cursor-h", Some(n), _) => p.h = n.clamp(0, MAX_CURSOR_H),
                ("motion", _, Some(b)) => p.motion = b,
                _ => return None,
            }
        }
        Some(p)
    }
}

/// 树中那一段消息流的纯数据状态。
#[derive(Clone, Debug, Default)]
pub struct FeedState {
    pub key: String,
    pub rows: Vec<Node>,
    /// 每一行里包含的节点 key（用于去重和失效清理）
    row_keys: Vec<Vec<String>>,
    row_inputs: Vec<Vec<String>>,
    /// 全部行用掉的 key
    pub keys: HashSet<String>,
    /// 当前是否停在最顶上（用于前插历史时不跳屏）
    pub at_top: bool,
    /// 停在最顶上时前面累计新插入的行数
    pub added_top: i32,
}

fn collect_keys(n: &Node, all: &mut Vec<String>, inputs: &mut Vec<String>) {
    all.push(n.key.clone());
    if n.kind == Kind::Input {
        inputs.push(n.key.clone());
    }
    for k in &n.kids {
        collect_keys(k, all, inputs);
    }
}

fn feed_in(kids: &[Node]) -> Option<String> {
    kids.iter()
        .find_map(|n| if n.kind == Kind::Feed { Some(n.key.clone()) } else { feed_in(&n.kids) })
}

/// `apply_tree` / `apply_feed` 结束后可能触发的副作用事件（供壳层派发给插件）。
#[derive(Clone, Debug, Default)]
pub struct DeclEffects {
    /// 需要发给插件的降级/校验问题。
    pub problems: Vec<Problem>,
    /// `offer` 自动填入输入框后附带要触发的动作（已按顺序收集）。
    pub offered_actions: Vec<Action>,
    /// 原先获得焦点的画布已离树或被替换为非画布：应发 `focus([false, key])`。
    pub lost_canvas_focus: Option<String>,
}

/// 单个声明式视图的完整状态容器（不依赖任何 GUI 控件库）。
#[derive(Clone, Debug, Default)]
pub struct DeclViewState {
    pub page: Option<Node>,
    /// `key -> (DraftState, last_seen_round)`
    drafts: HashMap<String, (DraftState, u64)>,
    /// `key -> ((scroll_y, seq), last_seen_round)`
    tops: HashMap<String, ((f32, i32), u64)>,
    /// `key -> (PenState, last_seen_round)`
    canvases: HashMap<String, (PenState, u64)>,
    pub feed: Option<FeedState>,
    /// 当前焦点所在的输入框或画布 key
    pub focus: String,
    /// 弹确认框时记下的焦点 key
    pub held_focus: String,
    pub round: u64,
}

impl DeclViewState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 接收插件发来的声明式整树 JSON，更新草稿/滚位/画布/消息流与焦点状态。
    pub fn apply_tree(&mut self, root: &J) -> Result<DeclEffects, String> {
        let (mut page, problems) = decl::parse(root)?;
        self.round += 1;
        let round = self.round;
        let prev_focus = self.focus.clone();
        let was_canvas = self.canvases.contains_key(&prev_focus);

        let feed_key = feed_in(&page.kids);
        let same_feed = feed_key.is_some() && feed_key == self.feed.as_ref().map(|f| f.key.clone());
        if !same_feed {
            self.feed = feed_key.map(|key| FeedState { key, ..FeedState::default() });
        }
        if let Some(f) = &self.feed {
            for k in f.row_inputs.iter().flatten() {
                if let Some(d) = self.drafts.get_mut(k) {
                    d.1 = round;
                }
            }
        }

        let mut offered = Vec::new();
        self.sync_nodes(&mut page.kids, round, &mut offered);
        self.page = Some(page);

        let mut lost_canvas_focus = None;
        if !prev_focus.is_empty() && (!self.has_focusable(&prev_focus) || self.canvases.contains_key(&prev_focus) != was_canvas) {
            self.focus.clear();
            if was_canvas {
                lost_canvas_focus = Some(prev_focus);
            }
        }

        forget_old(&mut self.drafts, round, KEPT);
        forget_old(&mut self.tops, round, KEPT);
        let here = self.canvases.values().filter(|s| s.1 == round).count();
        forget_old(&mut self.canvases, round, decl::MAX_CANVASES.saturating_sub(here));

        Ok(DeclEffects {
            problems,
            offered_actions: offered,
            lost_canvas_focus,
        })
    }

    /// 接收消息流增量消息（`Reset` / `Row` / `Append`）。
    pub fn apply_feed(&mut self, key: &str, op: &ListOp) -> Result<DeclEffects, String> {
        let round = self.round;
        let Some(f) = self.feed.as_mut().filter(|f| f.key == key) else {
            return Err("树里没有这段消息流".into());
        };
        let prev_first_key = f.rows.first().map(|r| r.key.clone());
        let (from, gone_keys, gone_inputs, vals) = match op {
            ListOp::Reset { reset } => (0, std::mem::take(&mut f.row_keys), std::mem::take(&mut f.row_inputs), reset.as_slice()),
            ListOp::Row { row, value } => {
                let i = *row as usize;
                if i >= f.rows.len() {
                    return Err("没有这一行".into());
                }
                let gk = vec![std::mem::take(&mut f.row_keys[i])];
                let gi = vec![std::mem::take(&mut f.row_inputs[i])];
                (i, gk, gi, std::slice::from_ref(value))
            }
            ListOp::Append { append } => (f.rows.len(), vec![], vec![], append.as_slice()),
        };
        for k in gone_keys.iter().flatten() {
            f.keys.remove(k);
        }
        for k in gone_inputs.iter().flatten() {
            if let Some(d) = self.drafts.get_mut(k) {
                d.1 = 0;
            }
        }
        let mut problems = Vec::new();
        let mut fresh_nodes = Vec::with_capacity(vals.len());
        let mut fresh_keys = Vec::with_capacity(vals.len());
        let mut fresh_inputs = Vec::with_capacity(vals.len());
        for (i, v) in vals.iter().enumerate() {
            let (n, bad) = decl::feed_row(v, &format!("{key}/{}", from + i), &mut f.keys);
            problems.extend(bad);
            problems.truncate(decl::MAX_PROBLEMS);
            let (mut all, mut ins) = (Vec::new(), Vec::new());
            collect_keys(&n, &mut all, &mut ins);
            fresh_nodes.push(n);
            fresh_keys.push(all);
            fresh_inputs.push(ins);
        }
        let mut offered = Vec::new();
        self.sync_nodes(&mut fresh_nodes, round, &mut offered);
        let f = self.feed.as_mut().expect("刚校验过");
        let top = f.at_top && !f.keys.contains(&self.focus);
        match op {
            ListOp::Reset { .. } => {
                if top
                    && let Some(first) = prev_first_key
                    && let Some(pos) = fresh_nodes.iter().position(|n| n.key == first)
                    && pos > 0
                {
                    f.added_top = f.added_top.wrapping_add(pos as i32);
                }
                f.rows = fresh_nodes;
                f.row_keys = fresh_keys;
                f.row_inputs = fresh_inputs;
            }
            ListOp::Row { .. } => {
                f.rows[from] = fresh_nodes.pop().unwrap();
                f.row_keys[from] = fresh_keys.pop().unwrap();
                f.row_inputs[from] = fresh_inputs.pop().unwrap();
            }
            ListOp::Append { .. } => {
                f.rows.extend(fresh_nodes);
                f.row_keys.extend(fresh_keys);
                f.row_inputs.extend(fresh_inputs);
            }
        }
        if !self.focus.is_empty() && !self.has_focusable(&self.focus) {
            self.focus.clear();
        }
        Ok(DeclEffects {
            problems,
            offered_actions: offered,
            lost_canvas_focus: None,
        })
    }

    fn sync_nodes(&mut self, nodes: &mut [Node], round: u64, offered: &mut Vec<Action>) {
        for n in nodes.iter_mut() {
            match n.kind {
                Kind::Input => {
                    self.canvases.remove(&n.key);
                    let entry = self.drafts.entry(n.key.clone()).or_insert_with(|| {
                        (
                            DraftState {
                                text: n.value.clone(),
                                seq: n.seq,
                                offer: None,
                                loads: 0,
                                fills: 0,
                            },
                            round,
                        )
                    });
                    entry.1 = round;
                    let d = &mut entry.0;
                    if d.seq != n.seq {
                        d.text = n.value.clone();
                        d.seq = n.seq;
                        d.loads = d.loads.wrapping_add(1);
                    }
                    if let Some(o) = n.offer.take().filter(|o| d.offer != Some(o.seq)) {
                        d.offer = Some(o.seq);
                        if d.text.is_empty() && !o.text.is_empty() {
                            d.text = o.text;
                            d.fills = d.fills.wrapping_add(1);
                            offered.extend(o.act);
                        }
                    }
                }
                Kind::List => {
                    let entry = self.tops.entry(n.key.clone()).or_insert(((0.0, n.seq), round));
                    if entry.0.1 != n.seq {
                        entry.0 = (0.0, n.seq);
                    }
                    entry.1 = round;
                }
                Kind::Canvas => {
                    self.drafts.remove(&n.key);
                    self.canvases.entry(n.key.clone()).or_insert((PenState::default(), round)).1 = round;
                }
                _ => {}
            }
            self.sync_nodes(&mut n.kids, round, offered);
        }
    }

    /// 树中当前激活的消息流 key。
    pub fn feed_key(&self) -> Option<&str> {
        self.feed.as_ref().map(|f| f.key.as_str())
    }

    /// 返回当前留存的所有画布：`(key, pen, is_in_current_tree)`。
    pub fn canvases(&self) -> Vec<(String, PenState, bool)> {
        self.canvases.iter().map(|(k, (pen, r))| (k.clone(), *pen, *r == self.round)).collect()
    }

    /// 更新指定画布的光标与移动状态；不存在或字段非法返回 `false`。
    pub fn set_pen(&mut self, key: &str, set: &Map<String, J>) -> bool {
        let Some((pen, _)) = self.canvases.get_mut(key) else {
            return false;
        };
        let Some(next) = pen.apply_set(set) else {
            return false;
        };
        *pen = next;
        true
    }

    pub fn draft(&self, key: &str) -> Option<&DraftState> {
        self.drafts.get(key).map(|(d, _)| d)
    }

    pub fn set_draft_text(&mut self, key: &str, text: String) {
        if let Some((d, _)) = self.drafts.get_mut(key) {
            d.text = text;
        }
    }

    /// 解析动作中的 `{"input": key}` 占位参数，并在派发成功后清空 `take` 标记的输入框草稿。
    pub fn resolve_action(&mut self, action: Action, extra_text: Option<&str>, mut emit: impl FnMut(String, Vec<J>) -> bool) -> bool {
        let taken = action.taken();
        let (name, mut args) = action.resolve(|key| self.drafts.get(key).map(|(d, _)| d.text.clone()));
        args.extend(extra_text.map(J::from));
        let sent = emit(name, args);
        if sent {
            for k in taken {
                if let Some((d, _)) = self.drafts.get_mut(&k)
                    && !d.text.is_empty()
                {
                    d.text.clear();
                    d.loads = d.loads.wrapping_add(1);
                }
            }
        }
        sent
    }

    pub fn scroll_top(&self, key: &str) -> f32 {
        self.tops.get(key).map_or(0.0, |((y, _), _)| *y)
    }

    pub fn set_scroll_top(&mut self, key: &str, y: f32) {
        if let Some(((top, _), _)) = self.tops.get_mut(key) {
            *top = y;
        }
    }

    pub fn set_feed_at_top(&mut self, key: &str, on: bool) {
        if let Some(f) = self.feed.as_mut().filter(|f| f.key == key) {
            f.at_top = on;
        }
    }

    /// 焦点变化：若属于画布且状态实际改变，返回 `Some(on)` 提示壳层通知插件。
    pub fn note_focus(&mut self, key: &str, on: bool) -> Option<bool> {
        let had = self.focus == key;
        if on {
            self.focus = key.to_string();
        } else if had {
            self.focus.clear();
        }
        if !(on && had) && self.canvases.contains_key(key) { Some(on) } else { None }
    }

    /// 弹确认框前暂存当前焦点。
    pub fn hold_focus(&mut self) {
        self.held_focus = self.focus.clone();
    }

    /// 确认框关闭后取出应恢复的焦点 key（若原节点已离树则返回空串表示交还给视图根）。
    pub fn take_refocus(&mut self) -> String {
        let key = std::mem::take(&mut self.held_focus);
        if self.has_focusable(&key) { key } else { String::new() }
    }

    pub fn drop_held_focus(&mut self) {
        self.held_focus.clear();
    }

    pub fn has_focusable(&self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        self.drafts.get(key).is_some_and(|(_, r)| *r == self.round) || self.canvases.get(key).is_some_and(|(_, r)| *r == self.round)
    }
}

fn forget_old<T>(kept: &mut HashMap<String, (T, u64)>, round: u64, max: usize) {
    let mut gone: Vec<(u64, String)> = kept.iter().filter(|(_, (_, r))| *r != round).map(|(k, (_, r))| (*r, k.clone())).collect();
    if gone.len() > max {
        gone.sort();
        for (_, k) in &gone[..gone.len() - max] {
            kept.remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pen_state_validates_and_clamps() {
        let p = PenState::default();
        let mut m = Map::new();
        m.insert("cursor-x".into(), json!(12));
        m.insert("cursor-y".into(), json!(34));
        m.insert("cursor-h".into(), json!(999_999));
        m.insert("motion".into(), json!(true));
        let next = p.apply_set(&m).unwrap();
        assert_eq!(
            next,
            PenState {
                x: 12,
                y: 34,
                h: MAX_CURSOR_H,
                motion: true
            }
        );

        let mut bad = Map::new();
        bad.insert("unknown".into(), json!(1));
        assert!(p.apply_set(&bad).is_none());
    }

    #[test]
    fn drafts_off_tree_kept_and_seq_offer_rules() {
        let mut st = DeclViewState::new();
        let tree1 = json!({
            "type": "page",
            "children": [
                {"type": "input", "key": "msg", "value": "初值", "seq": 1},
                {"type": "canvas", "key": "screen"}
            ]
        });
        let eff = st.apply_tree(&tree1).unwrap();
        assert!(eff.problems.is_empty());
        assert_eq!(st.draft("msg").unwrap().text, "初值");

        // 用户编辑后同 seq 重刷不覆盖
        st.set_draft_text("msg", "用户打的字".into());
        st.apply_tree(&tree1).unwrap();
        assert_eq!(st.draft("msg").unwrap().text, "用户打的字");

        // 切到另一页后离树草稿仍保留
        let other = json!({"type": "page", "children": [{"type": "text", "key": "t", "text": "hi"}]});
        st.apply_tree(&other).unwrap();
        assert_eq!(st.draft("msg").unwrap().text, "用户打的字");

        // 切回来且 seq 变化时覆盖为新值
        let tree2 = json!({
            "type": "page",
            "children": [{"type": "input", "key": "msg", "value": "", "seq": 2, "offer": {"seq": 1, "text": "建议草稿"}}]
        });
        st.apply_tree(&tree2).unwrap();
        assert_eq!(st.draft("msg").unwrap().text, "建议草稿");
        assert_eq!(st.draft("msg").unwrap().fills, 1);

        // 同一 offer seq 不重复填入
        st.set_draft_text("msg", String::new());
        st.apply_tree(&tree2).unwrap();
        assert_eq!(st.draft("msg").unwrap().text, "");
    }

    #[test]
    fn focus_hold_and_canvas_leave_notifies() {
        let mut st = DeclViewState::new();
        let tree = json!({
            "type": "page",
            "children": [{"type": "canvas", "key": "term"}]
        });
        st.apply_tree(&tree).unwrap();
        assert_eq!(st.note_focus("term", true), Some(true));
        // 重复拿焦点只通知一次
        assert_eq!(st.note_focus("term", true), None);
        st.hold_focus();
        assert_eq!(st.take_refocus(), "term");

        // 画布离树时上报失去画布焦点
        let empty = json!({"type": "page", "children": []});
        let eff = st.apply_tree(&empty).unwrap();
        assert_eq!(eff.lost_canvas_focus.as_deref(), Some("term"));
        assert!(st.focus.is_empty());
    }

    #[test]
    fn feed_reset_row_append_and_top_insert_counter() {
        let mut st = DeclViewState::new();
        let page = json!({"type": "page", "children": [{"type": "feed", "key": "chat"}]});
        st.apply_tree(&page).unwrap();
        assert_eq!(st.feed_key(), Some("chat"));

        st.apply_feed(
            "chat",
            &ListOp::Reset {
                reset: vec![json!({"type": "user", "key": "m2", "text": "hello"})],
            },
        )
        .unwrap();
        assert_eq!(st.feed.as_ref().unwrap().rows.len(), 1);

        // 停在顶部时前面插入 2 条更早历史，计数 +2
        st.set_feed_at_top("chat", true);
        st.apply_feed(
            "chat",
            &ListOp::Reset {
                reset: vec![
                    json!({"type": "user", "key": "m0", "text": "old0"}),
                    json!({"type": "user", "key": "m1", "text": "old1"}),
                    json!({"type": "user", "key": "m2", "text": "hello"}),
                ],
            },
        )
        .unwrap();
        assert_eq!(st.feed.as_ref().unwrap().added_top, 2);

        // 追加与改行
        st.apply_feed(
            "chat",
            &ListOp::Append {
                append: vec![json!({"type": "reply", "key": "r1", "children": [{"type": "text", "key": "rt", "text": "a"}]})],
            },
        )
        .unwrap();
        assert_eq!(st.feed.as_ref().unwrap().rows.len(), 4);
        st.apply_feed(
            "chat",
            &ListOp::Row {
                row: 3,
                value: json!({"type": "reply", "key": "r1", "children": [{"type": "text", "key": "rt", "text": "ab"}]}),
            },
        )
        .unwrap();
        assert_eq!(st.feed.as_ref().unwrap().rows[3].kids[0].text, "ab");
    }

    #[test]
    fn off_tree_drafts_evict_oldest_beyond_32() {
        let mut st = DeclViewState::new();
        for i in 0..35 {
            let key = format!("k{i}");
            let tree = json!({"type": "page", "children": [{"type": "input", "key": key, "value": format!("v{i}")}]});
            st.apply_tree(&tree).unwrap();
        }
        // 在树里的 1 个（k34）+ 树外保留最近 32 个（k2..k33），最早的 k0、k1 应被淘汰
        assert!(st.draft("k0").is_none());
        assert!(st.draft("k1").is_none());
        assert_eq!(st.draft("k2").unwrap().text, "v2");
        assert_eq!(st.draft("k34").unwrap().text, "v34");
    }
}
