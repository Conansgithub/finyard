//! 最小的插件：一个计数，点一下加一，所有视图一起变。
use finyard_plugin::App;

struct Counter {
    n: i64,
}

fn main() {
    App::new(Counter { n: 0 })
        .on_open(|s, cx, view, _w, _h| cx.set(view, "count", s.n))
        .on("add-one", |s, cx, _view, _args| {
            s.n += 1;
            cx.set_all("count", s.n)
        })
        .run();
}
