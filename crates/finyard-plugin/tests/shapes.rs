//! 每一种消息：设计说明里的例子能解回来，编回去逐字段一样。
//! 例子里写成「…」的地方填了具体的值。

use finyard_plugin::proto::{HostMsg, Limits, ListOp, Outcome, PluginMsg, rows};
use serde_json::{Value, json};

fn round<T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug>(example: Value) -> T {
    let m: T = serde_json::from_value(example.clone()).unwrap_or_else(|e| panic!("解不回来：{example}：{e}"));
    assert_eq!(serde_json::to_value(&m).unwrap(), example, "编回去不一样：{m:?}");
    m
}

#[test]
fn host_to_plugin() {
    let limits = serde_json::to_value(Limits::DEFAULT).unwrap();
    let theme = json!({"desk": "#E2DED4", "font-family": "PingFang SC", "unit": 4, "dark": false});
    let examples = [
        json!({"t":"hello","protocol":1,"host":"0.1.0","plugin_id":"finyard.example","limits":limits,"theme":theme}),
        json!({"t":"bye"}),
        json!({"t":"ping","n":42}),
        json!({"t":"view_open","view":7,"w":600,"h":400}),
        json!({"t":"view_resize","view":7,"w":640,"h":400}),
        json!({"t":"view_close","view":7}),
        json!({"t":"cb","view":7,"name":"add-one","args":[]}),
        json!({"t":"warn","code":"type","view":7,"name":"count"}),
        json!({"t":"warn","code":"line"}),
        json!({"t":"warn","code":"busy"}),
        json!({"t":"theme","theme":theme}),
        json!({"t":"confirm_result","req":17,"answer":0}),
        json!({"t":"confirm_result","req":17,"answer":null,"reason":"busy"}),
        json!({"t":"confirm_result","req":17,"answer":null,"reason":"view_closed"}),
        json!({"t":"reply","id":5,"ok":[{"id":"finyard.example"}]}),
        json!({"t":"reply","id":5,"err":{"code":"denied","text":"不给"}}),
        json!({"t":"reply","id":5,"err":{"code":"too_large"}}),
        json!({"t":"event","cap":"host.plugins","name":"changed","data":{"id":"finyard.example"}}),
    ];
    for e in examples {
        round::<HostMsg>(e);
    }
    let r: HostMsg = round(json!({"t":"reply","id":5,"ok":[]}));
    assert!(matches!(
        r,
        HostMsg::Reply {
            id: 5,
            result: Outcome::Ok(_),
            conn: false
        }
    ));
}

#[test]
fn plugin_to_host() {
    let examples = [
        json!({"t":"hello","protocol":1,"sdk":"finyard-plugin 0.1.0"}),
        json!({"t":"pong","n":42}),
        json!({"t":"set","view":7,"name":"count","value":3}),
        json!({"t":"list","view":7,"name":"rows","reset":[{"a":1},{"a":2}]}),
        json!({"t":"list","view":7,"name":"rows","row":5,"value":{"a":3}}),
        json!({"t":"view_ready","view":7}),
        json!({"t":"ui","view":7,"root":{"type":"page","children":[{"type":"text","text":"好"}]}}),
        json!({"t":"confirm","req":17,"view":7,"title":"删除？","text":"…","buttons":["删除","取消"],"danger":0,"cancel":1}),
        json!({"t":"confirm","req":18,"view":7,"title":"删除？","text":"…","buttons":["删除"],"danger":0}),
        json!({"t":"confirm","req":19,"view":7,"title":"保存？","text":"…","buttons":["保存","不保存"]}),
        json!({"t":"notify","level":"info","text":"已保存"}),
        json!({"t":"notify","level":"warn","text":"慢"}),
        json!({"t":"notify","level":"error","text":"坏了"}),
        json!({"t":"call","id":5,"cap":"host.plugins","method":"list","args":{}}),
    ];
    for e in examples {
        round::<PluginMsg>(e);
    }
    let m: PluginMsg = round(json!({"t":"list","view":7,"name":"rows","row":5,"value":{}}));
    assert!(matches!(
        m,
        PluginMsg::List {
            op: ListOp::Row { row: 5, .. },
            ..
        }
    ));
}

#[test]
fn bad_messages_do_not_parse() {
    for bad in [
        json!({"t":"made_up"}),
        json!({"t":"ping"}),
        json!({"t":"notify","level":"loud","text":"x"}),
        json!({"t":"list","view":7,"name":"rows"}),
    ] {
        assert!(
            serde_json::from_value::<HostMsg>(bad.clone()).is_err() && serde_json::from_value::<PluginMsg>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn limits_match_c5() {
    let l = Limits::DEFAULT;
    assert_eq!((l.line_bytes, l.value_bytes, l.view_bytes, l.list_rows), (1 << 20, 1000 * 1024, 4 << 20, 2000));
    assert_eq!((l.inbox_msgs, l.inbox_bytes, l.inbox_total_bytes), (1024, 8 << 20, 32 << 20));
    assert_eq!((l.rate_per_sec, l.rate_burst, l.outbox_msgs, l.outbox_bytes), (2000, 4000, 128, 1 << 20));
    assert_eq!((l.host_line_bytes, l.calls, l.confirms_per_view, l.notify_per_10s), (256 << 10, 16, 1, 5));
    // 嵌着的数组各层相加。
    assert_eq!(rows(&json!([{"a": [1, 2]}, {"a": []}])), 4);
}

/// 插件给插件的消息、列表往后加，照 `step2-details.md` 的 P2、R1 的例子。
#[test]
fn p2p_shapes() {
    use finyard_plugin::proto::{ListOp, Outcome, short_ok};
    let host = [
        json!({"t":"event","sub":6,"name":"items","data":{"a":1}}),
        json!({"t":"event","cap":"host.plugins","name":"changed","data":{}}),
        json!({"t":"unsub","sub":6,"reason":"down"}),
        json!({"t":"peer","id":"finyard.claude","name":"Claude Code","caps":["agent"],"state":"up"}),
        json!({"t":"serve","id":88,"from":"finyard.chat","from_gen":3,"cap":"agent","method":"send","args":{}}),
        json!({"t":"serve","id":89,"from":"finyard.chat","from_gen":3,"cap":"agent","method":"conv","args":{},"sub":true}),
        // V3：转交连接
        json!({"t":"serve","id":90,"from":"finyard.term","from_gen":5,"cap":"ssh.shell","method":"open","args":{},"conn":true}),
        json!({"t":"reply","id":5,"ok":{"session":"s17"},"conn":true}),
    ];
    for v in host {
        let m: HostMsg = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&m).unwrap(), v, "来回不一样");
    }
    let plugin = [
        json!({"t":"call","id":5,"cap":"agent","to":"finyard.claude","method":"send","args":{}}),
        json!({"t":"call","id":5,"cap":"host.plugins","method":"list","args":{}}),
        json!({"t":"call","id":5,"cap":"ssh.shell","to":"finyard.ssh","method":"open","args":{},"conn":true}),
        json!({"t":"sub","id":6,"cap":"agent","to":"finyard.claude","method":"conv","args":{}}),
        json!({"t":"unsub","sub":6}),
        json!({"t":"unsub","sub":88,"reason":"no_conv"}),
        json!({"t":"served","id":88,"ok":{"x":1}}),
        json!({"t":"served","id":88,"err":{"code":"no_conv"}}),
        json!({"t":"emit","sub":88,"name":"items","data":{}}),
        json!({"t":"list","view":7,"name":"rows","append":[{"a":1}]}),
    ];
    for v in plugin {
        let m: PluginMsg = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&m).unwrap(), v, "来回不一样");
    }
    let m: PluginMsg = serde_json::from_value(json!({"t":"served","id":1,"err":{"code":"x"}})).unwrap();
    assert!(matches!(m, PluginMsg::Served { result: Outcome::Err(_), .. }));
    let m: PluginMsg = serde_json::from_value(json!({"t":"list","view":7,"name":"rows","append":[]})).unwrap();
    assert!(matches!(m, PluginMsg::List { op: ListOp::Append { .. }, .. }));
    assert!(short_ok("no_conv") && short_ok("a.b-c_1") && !short_ok("") && !short_ok("Bad") && !short_ok(&"a".repeat(65)));
}
