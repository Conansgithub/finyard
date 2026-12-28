//! 最小的声明式界面插件（docs/decl-ui.md）：一个数、一个输入框、两个按钮。
//! 清单里写 `[ui]` 和 `mode = "declarative"`，不用带界面文件，放在用户的插件目录里就能启用。
use finyard_plugin::serde_json::{Value, json};
use finyard_plugin::{App, Ctx, Error};

struct Counter {
    n: i64,
    hello: String,
}

impl Counter {
    /// 界面从头到尾就是这一棵树：东西变了就整棵再发一次。
    fn page(&self) -> Value {
        json!({"type": "page", "children": [
            {"type": "header", "text": "计数", "badge": self.n.to_string(), "children": [
                {"type": "button", "text": "加一", "tone": "primary", "action": {"name": "add", "args": [1]}}
            ]},
            {"type": "divider"},
            {"type": "input", "key": "name", "placeholder": "你的名字", "submit": {"name": "greet", "args": [{"input": "name"}]}},
            {"type": "toolbar", "children": [
                {"type": "button", "text": "打招呼", "action": {"name": "greet", "args": [{"input": "name"}]}}
            ]},
            {"type": "text", "text": self.hello}
        ]})
    }

    fn show(&self, cx: &Ctx<Counter>) -> Result<(), Error> {
        cx.views().into_iter().try_for_each(|v| cx.ui(v, self.page()))
    }
}

fn main() {
    App::new(Counter { n: 0, hello: String::new() })
        .on_open(|c, cx, _, _, _| c.show(cx))
        .on("add", |c, cx, _, args| {
            c.n += args[0].as_i64().unwrap_or(0);
            c.show(cx)
        })
        .on("greet", |c, cx, _, args| {
            c.hello = format!("{}，好。", args[0].as_str().unwrap_or(""));
            c.show(cx)
        })
        .run();
}
