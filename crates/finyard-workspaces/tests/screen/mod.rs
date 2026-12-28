//! 纯声明式协议校验夹具：直接用 `finyard-shell` 的 `DeclViewState` 解析与校验插件发来的声明式整树和消息流，
//! 不依赖任何 GUI 渲染后端。保留零降级断言、事件名覆盖收集与协议处理耗时测量。
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use finyard_core::proto::ListOp;
use finyard_plugin::serde_json::Value;
use finyard_shell::decl_state::DeclViewState;

pub struct Screen {
    state: DeclViewState,
    seen: Value,
    /// 画过的树里出现过的事件名
    pub events: BTreeSet<String>,
    w: u32,
    h: u32,
}

fn names(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| names(x, out)),
        Value::Object(o) => {
            if let (Some(Value::String(n)), true) = (o.get("name"), o.contains_key("args")) {
                out.insert(n.clone());
            }
            o.values().for_each(|x| names(x, out));
        }
        _ => {}
    }
}

impl Screen {
    pub fn new(w: u32, h: u32) -> Screen {
        Screen {
            state: DeclViewState::new(),
            seen: Value::Null,
            events: BTreeSet::new(),
            w,
            h,
        }
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        (self.w, self.h) = (w, h);
    }

    /// 换成插件最近发来的那棵树，没变不换。有一处要降级或结构不合法就失败。返回换了没有。
    pub fn set(&mut self, tree: &Value) -> bool {
        if *tree == self.seen {
            return false;
        }
        let effects = self.state.apply_tree(tree).expect("声明式树解析失败");
        assert!(effects.problems.is_empty(), "声明式树存在降级问题：{:?}", effects.problems);
        names(tree, &mut self.events);
        self.seen = tree.clone();
        true
    }

    /// 消息流换成这些行。有一处要降级或结构不合法就失败。
    pub fn feed(&mut self, key: &str, rows: &Value) {
        let reset = rows.as_array().cloned().unwrap_or_default();
        names(rows, &mut self.events);
        let effects = self.state.apply_feed(key, &ListOp::Reset { reset }).expect("消息流更新失败");
        assert!(effects.problems.is_empty(), "消息流存在降级问题：{:?}", effects.problems);
    }

    /// 验证当前树快照完整性并统计耗时（无 GUI 离屏帧绘制）。
    pub fn draw(&mut self) -> Duration {
        let t = Instant::now();
        assert!(self.state.page.is_some(), "尚未载入声明式根节点");
        let _ = (self.w, self.h);
        t.elapsed()
    }

    /// 如设置了 `UI_SHOTS=<目录>`，将当前树 JSON 落盘供排障对照。
    pub fn shot(&mut self, name: &str) {
        self.draw();
        let Ok(dir) = std::env::var("UI_SHOTS") else {
            return;
        };
        if dir.is_empty() {
            return;
        }
        let dir = Path::new(&dir);
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join(format!("{name}.json"));
        if let Ok(text) = finyard_plugin::serde_json::to_string_pretty(&self.seen) {
            let _ = std::fs::write(path, text);
        }
    }
}
