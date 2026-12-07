# finyard 插件协议（版本 1）

给用别的语言写插件的人看。Rust 插件直接用 `crates/finyard-plugin` 里的小库，它替你守下面的规矩。

## 通道

- 插件是一个进程，由主程序起。
- 主程序发给插件：插件的**标准输入**。
- 插件发给主程序：插件的**标准输出**。
- **标准错误是日志**。主程序把它写进 `logs/plugins/<插件 id>.log`。一行最多 8 KB，多的截掉。
- 每行一个 JSON 对象，UTF-8，以 `\n` 结尾。JSON 里不能有裸换行。
- 每条消息都有 `"t"`，说它是哪种。
- 你是谁，主程序按管道认，不看消息里写的任何 id。

起插件时主程序给的环境变量：`FINYARD_PLUGIN_ID`、`FINYARD_PLUGIN_DIR`、`FINYARD_DATA_DIR`（插件自己存东西的目录）、`FINYARD_PROTOCOL=1`。工作目录是插件文件夹。

## 插件必须守的几条

1. **只有一个出口。** 启动后第一件事：
   - 把 0 号、1 号描述符各复制一份到新号上，新号带「执行时关闭」（`fcntl(fd, F_DUPFD_CLOEXEC, 3)`）。之后只用新号收发协议。
   - 把 0 号换成 `/dev/null`，1 号换成标准错误（`dup2(2, 1)`）。
   - 这样你代码里随手打印的字进日志，不会弄坏协议；你起的子进程也拿不到协议管道。
2. **一条消息一次写完整一行。** 只用一个线程写协议管道。两个线程同时写，行会交错，主程序会把坏行丢掉。
3. **回 `pong`。** 收到 `ping` 就回同一个 `n` 的 `pong`。回 `pong` 要和处理别的消息在同一个循环里，按收到的先后来，不要另开线程专门回。你卡住超过 3 秒，主程序就在你的分区上标「没响应」。
4. **读到输入结束就退出。** 标准输入读到结尾，说明主程序没了，马上退出。收到 `bye` 要在 1 秒内退出，否则会被强行收掉。
5. **守上限。** 见下面「上限」。超了的消息会被丢掉，发得太多会被结束进程。
6. **不认识的 `t` 忽略**，接着处理下一条。

## 握手

1. 主程序起你之后，先发 `hello`。
2. 你在 **1.5 秒内**回自己的 `hello`。
3. 之后主程序才开始发视图（`view_open`）。握手前不要发别的消息。

主程序发的：

```json
{"t":"hello","protocol":1,"host":"0.1.0","plugin_id":"finyard.example","limits":{"line_bytes":1048576,"…":"…"},"theme":{"desk":"#E2DED4","…":"…","dark":false}}
```

你回的：

```json
{"t":"hello","protocol":1,"sdk":"my-plugin-lib 0.3"}
```

- `protocol` 是协议版本，现在是 `1`。主程序只认 `1`。
- 主程序发来的 `protocol` 你不认识：照样回你自己的版本，然后退出。主程序会标「出错」，写明双方版本。
- `sdk`：你用的库叫什么、什么版本，只用来看日志。
- `theme`：当前主题的全部值，一个平铺的 JSON 对象：颜色是 `"#RRGGBB"` 字符串，字号、尺寸是数值，字体名是字符串，`dark` 是布尔值（键名参见内置主题插件 `plugins/light/theme.toml`）。
- `limits`：下面「上限」那张表的数。

## 视图

你的插件每放进一个分区，就是一个视图。主程序给每个视图一个编号，一次运行里不重复用。同一个插件开两个分区，就是两个视图，数据要不要共用你自己定。

主程序发的：

```json
{"t":"view_open","view":7,"w":600,"h":400}
{"t":"view_resize","view":7,"w":640,"h":400}
{"t":"view_close","view":7}
```

- 宽高是逻辑像素。
- 收到 `view_open`、把初始数据发完后，回 `{"t":"view_ready","view":7}`。
- `view_close` 之后别再往这个视图发东西，发了会被丢掉。
- 插件重启后，视图编号全换新的。

## 属性、列表、回调

属性和回调都声明在你界面文件的 `export global Bridge` 里。

你发的：

```json
{"t":"set","view":7,"name":"count","value":3}
{"t":"list","view":7,"name":"rows","reset":[{"title":"a"},{"title":"b"}]}
{"t":"list","view":7,"name":"rows","row":1,"value":{"title":"b2"}}
{"t":"view_ready","view":7}
```

- `set`：设一个属性。
- `list` 带 `reset`：列表换整张。
- `list` 带 `row` 和 `value`：改一行。`row` 从 0 数，必须小于当前行数。
- 消息按你发的先后逐条生效。

主程序发的回调：

```json
{"t":"cb","view":7,"name":"add-one","args":[]}
```

回调没有返回值。要回结果，就设一个属性回去。

你发错了（类型不对、越界、一行太长），主程序丢掉那条，回一条 `warn`：

```json
{"t":"warn","code":"type","view":7,"name":"count"}
{"t":"warn","code":"range","view":7,"name":"rows"}
{"t":"warn","code":"line"}
{"t":"warn","code":"busy"}
```

`code`：`type` 类型不对，`range` 越界或超上限，`line` 一行太长，`busy` 通知条发得太多。同一个名字每分钟最多回一次。`warn` 不会结束你的进程，记日志就行。

- 回给你的 `name` 最多 64 字节，长的截掉。
- 一代里不同的错名字超过 256 个：后面新的名字不再一个个回，合成一条不带 `name` 的 `warn`，也是每分钟最多一次。进程重启以后重新数。

列表往后加：`{"t":"list","view":7,"name":"rows","append":[{…},{…}]}`。核对照换整张：每一行的类型对，加完以后各层行数不超过 2000、这个属性不超过 1000 KiB、这个视图不超过 4 MiB。有一处不对整条丢掉，回 `warn`。

## 界面文件里不准用的内置元件

主程序加载你的界面文件时先做语法检查，下面这几个内置元件当元件用、或者 `inherits` 它，都会被拒：分区显示「界面文件有错」，带文件、行、列，你的进程不起。名字后面跟注释（`TextInput /* … */ { }`、`TextInput // …` 换行再写 `{`）一样被拒：只看名字本身。自己的元件名字里只是含有这些字（比如 `MyTextInputLike`）不拒。

| 元件 | 为什么 | 用什么 |
|---|---|---|
| `TextInput` | 它画光标和选中的底色 | 元件库的 `TextField` |
| `StyledText` | 它的字（`@markdown`）能带下划线、删除线、行内代码的底色 | 元件库的 `Label` |
| `Tooltip` | 它的 `text` 也是这种带样式的字，同上；它也是一个弹出层 | 暂不开放 |
| `PopupWindow` | 弹出层 | 暂不开放 |
| `ContextMenuArea` | 右键菜单，是弹出层 | 暂不开放 |
| `MenuBar` | 菜单栏，它的菜单是弹出层 | 暂不开放 |
| `SystemTrayIcon` | 画在主窗口外面（系统的状态栏），还带菜单 | 暂不开放 |

前三个的原因：Slint 1.18.1 的软件渲染器画这几样东西时（`fill_rectangle`），把坐标转成 16 位整数，一行字超过 32767 个物理像素（2 倍缩放下约 1170 个汉字）就 panic，整个主程序跟着退出。画普通字的那条路（`Text`、元件库的 `Label`）没有这个毛病。元件库的 `TextField` 有字宽上限：排出来超过 8000 逻辑像素（14 号字约 570 个汉字）的那一次改动不收，下面显示「太长了，这里放不下」；经属性设进去的也一样。

查过、没拒的：`Text`（不画下划线、删除线、底色）；`TextField`、`SelectText`、`Label` 等元件库的元件。上游 Slint 修复后将按版本评估放开。

后四个（和 `Tooltip`）的原因：弹出层不受分区的裁剪，能盖住标题栏、别的分区和主程序真的确认框，甚至伪造系统提示。名单对照 Slint 1.18.1 编译器内置元件定义（`builtin_elements.rs`）与降级逻辑（`lower_popups.rs`、`lower_menus.rs`、`lower_tooltips.rs`）整理；`Menu`、`MenuItem`、`MenuSeparator` 仅能置于 `MenuBar` 或 `ContextMenuArea` 内，因此随之禁用。元件库 `@finyard` 自身不使用这些元件。

## 主题

换主题时主程序发：

```json
{"t":"theme","theme":{"desk":"#0B0A09","…":"…","dark":true}}
```

`theme` 和 `hello` 里的一样。界面由主程序重画，你不用管；画像素的插件可以看 `dark`。

## 确认框、通知条

你发的确认框：

```json
{"t":"confirm","req":17,"view":7,"title":"删除？","text":"删了就没了","buttons":["删除","取消"],"danger":0,"cancel":1}
```

- `req` 你自己编，本进程里不重复。
- `danger` 可以不写：哪个按钮是危险的，从 0 数。不写就是没有危险按钮。
- `cancel` 可以不写。按 Esc 等于点它。
- 必须带 `view`。

主程序回：

```json
{"t":"confirm_result","req":17,"answer":0}
{"t":"confirm_result","req":17,"answer":null,"reason":"busy"}
{"t":"confirm_result","req":17,"answer":null,"reason":"view_closed"}
{"t":"confirm_result","req":17,"answer":null,"reason":"invalid"}
```

- `answer` 是点了第几个按钮。
- `answer` 是 `null`：框没弹，或者没等到人答。看 `reason`，一共三种：
  - `busy`：这个视图已经有一个框开着。
  - `view_closed`：框还没答视图就关了；或者你发的时候，带的视图已经不在了、不是你这一代的。
  - `invalid`：`buttons` 是空的，或者多于 4 个。同时还会收到一条 `warn`，`code` 是 `type`。
- 每个 `confirm` 都会有一个回答，不用自己设超时。唯一的例外是你的进程先结束了。
- 按钮最多 4 个。太长的字主程序只在显示时截断：标题 200 字、正文 2000 字、每个按钮 20 字。
- 默认圈着第一个不是 `danger` 的按钮，回车答它。**按钮全是危险的（比如只有一个危险按钮）时什么都不圈**：回车不答，要人用 Tab 或鼠标选。
- `cancel` 和 `danger` 指同一个按钮时，Esc 不答（Esc 不会替人点危险按钮）。
- 插件崩了重启，旧的 `req` 不会有回答。

你发的通知条，没有回答：

```json
{"t":"notify","level":"info","text":"已保存"}
```

`level` 只有 `info`、`warn`、`error`。

## 文件夹选择框

请主程序弹系统的文件夹选择框：

```json
{"t":"pick","req":18,"view":7,"kind":"folder","title":"选一个文件夹","start":"/Users/…"}
```

主程序回：

```json
{"t":"pick_result","req":18,"path":"/Users/…/proj"}
{"t":"pick_result","req":18,"path":null,"reason":"cancel"}
```

- `req` 你自己编，和确认框一样。`view` 必须是这一代开着的视图。
- `kind` 现在只有 `folder`：只能选文件夹，不能新建。
- `title` 是框里的一行说明，最多 200 字。`start` 可以不给，是从哪个文件夹开始看。
- 每个 `pick` 都有一个回答，除非你这一代已经结束了：
  - 选了：`path` 是选的文件夹。
  - `cancel`：人取消了。
  - `busy`：这个视图已经有一个选择框开着。
  - `view_closed`：视图已经关了，或者框开着时视图被关了。
  - `invalid`：不认识的 `kind`。
- 框是挂在主窗口上的。框开着时，主窗口别的地方照常画，插件照常收消息。
- 主程序的日志记下：谁问的、哪个视图、`req`、结果（选了什么、取消、为什么没弹）。

## 用主程序的能力：`call`

```json
{"t":"call","id":5,"cap":"host.plugins","method":"list","args":{}}
```

主程序一定回一条，`ok` 和 `err` 二选一：

```json
{"t":"reply","id":5,"ok":[]}
{"t":"reply","id":5,"err":{"code":"denied","text":"…"}}
```

- `id` 你自己编，本进程里不重复。
- 常见的 `err.code`：`denied` 没权限，`busy` 同时在等的太多，`timeout` 主程序办事超过 5 秒，`too_large` 回包太大。
- 你这边也要设超时，别永远等。Rust 小库默认 10 秒，可以设 1 到 60 秒。超时之后才到的同 `id` 回包，丢掉。
- **等回包的时候照常回 `pong`。** 等主程序不算卡住。这段时间到的别的消息先排着，等你手上这件事办完再按顺序处理。
- 等回包的时候标准输入读到结尾，或收到 `bye`：别等了，马上当失败处理，然后退出。
- 调过 `watch` 之后，主程序会发事件：

```json
{"t":"event","cap":"host.plugins","name":"changed","data":{}}
```

现在只有一项能力 `host.plugins`，只给内置且在清单里写了 `uses = ["host.plugins"]` 的插件用。调别的插件提供的能力，见下面「插件给插件」。

### `host.plugins` 的方法

| 方法 | `args` | 什么时候回 | `ok` |
|---|---|---|---|
| `list` | `{}` | 当场 | 数组，每个插件一项，见下。超过 200 个回 `err.code = "too_many"` |
| `watch` | `{}` | 当场 | `{}`。之后状态有变化就发 `changed` 事件 |
| `health` | `{}` | 当场 | `{"items":[…]}`，主程序自己的毛病，见下 |
| `enable`、`disable`、`restart` | `{"id":…}`；`enable` 可以多带一个 `"copy"`，见下 | 有结论才回：启用到「在跑」或「已启用」、停用到「已停」、重启到新的一代在跑；超过 5 秒回 `timeout` | 这个插件的记录 |
| `logs` | `{"id":…,"lines":N}` | 当场 | `{"lines":[…],"truncated":…}`，最后 N 行（不给按 200），整条最多 64 KiB |
| `set_theme` | `{"id":…}` | 当场 | `{}` |

- `enable` 带了 `copy`（取自 `list` 或 `changed` 里那一项的 `copy`）：主程序先核对这个 `id` 当前待启用版本的 `copy` 是否一致，不一致则拒绝启用，回 `err.code = "changed"`，`text` 为「插件在确认期间变了，请重新确认」。插件管理与分区上的启用确认框答「启用」时均需带上该 `copy`。不带 `copy` 时不核对；但用户插件停用后清单新增了未同意过的 `uses`（`list` 里 `uses_changed` 为真）时，不带 `copy` 的启用会被拒绝并回 `changed`（`text` 为「插件的清单多写了要用的能力，请重新确认」），需按 `ask` 重新确认并携带新的 `copy`。
- 「不在了」（`gone`）的插件调 `disable`：删掉它的启用记录，这一项从列表里拿掉，`changed` 里是 `{"key":…,"removed":true}`。当场回 `{}`。
- 动作做不了：`not_found`（没有这个 `id`）、`not_allowed`（现在的状态不能做这个动作）、`failed`（做了，但到了别的定下来的状态，`text` 写原因）、`denied`（停用固定的插件，或者在它在跑、启动中时重启它）、`changed`（带的 `copy` 对不上，见上）。
- 固定的插件：内置并且清单里写了 `uses = ["host.plugins"]` 的插件（现在只有插件管理）。谁来停用它都回 `denied`；它在跑、启动中时谁来重启它也回 `denied`，它「出错」「没响应」时可以重启。`settings.json` 里把它写成停用也不认，照样起。

`list` 每一项的字段：`key`（`b/<文件夹>` 内置、`u/<文件夹>` 用户的）、`id`、`dir`、`path`（插件文件夹的完整路径）、`source`（`builtin`、`user`）、`kind`（`ui`、`process`、`data`）、`name`、`version`、`description`、`author`、`theme`（是不是主题插件）、`in_use`（是不是正在用的那套主题）、`fixed`（是不是固定的插件）、`provides`（提供的能力列表）、`uses`（使用的能力列表）、`used_by`（当前依赖它的已启用插件 ID 列表）、`uses_changed`（用户插件清单是否新增了未确认的 `uses`）、`state`、`reason`、`state_since_unix_ms`、`generation`、`pid`、`mem`（字节，没有进程是 `null`）、`copy`、`ask`。

- `copy`：「这一份」的记号，一串 16 位的十六进制。列表的键、文件夹路径、读出来的清单内容，变了哪一样它都变。每次主程序启动重新算，不要存下来跨次用。
- `ask`：启用前要不要先问人。用户目录中新发现（`discovered`）或清单新增了 `uses` 能力的插件会返回 `{"title":…,"text":…}`，界面照此弹确认框（按钮「启用」「取消」）；其余情况为 `null`，可直接启用。是否询问统一由主程序判断。

`state` 的值：`discovered`、`stopped`、`manifest_error`、`duplicate`、`starting`、`running`、`unresponsive`、`error`、`gone`、`enabled`。在跑的插件清单变坏了，列表里只有一份 `manifest_error`，`id` 照启用记录填。

`changed` 事件的 `data` 有三种：
- 一个插件的记录，和 `list` 里的一样，不带 `mem`；
- `{"key":…,"removed":true}`：这一项从列表里没了；
- `{"health":{"items":[…]}}`：主程序自己的毛病变了，和 `health` 的回包一样。

`health` 的每一项：`{"kind":…,"text":…,"since_unix_ms":…,"count":…}`。平时是空数组。`kind` 有四种：
- `watch`：插件目录监听失效。恢复了就没有这一项。
- `watcher`：看门进程不再起，主程序被强杀时在跑的插件收不掉。
- `thread_stuck`：有线程 3 秒没结束，`count` 是次数。
- `reap`：收插件进程时列进程失败、发信号失败、没权限、根身份不符，`count` 是次数。
后三种这次运行里只增不减。

## 插件给插件

一个插件可以给别的插件提供能力，别的插件可以用。主程序只当中间人：查清单、转消息、一边没了告诉另一边。

### 清单

```toml
provides = ["agent"]   # 我提供的
uses = ["agent"]       # 我要用的
```

- 能力名的写法和 `id` 一样（小写字母、数字、`.`、`-`，最长 64）。`host.` 开头的归主程序。
- 下面几种算「清单有错」，不能启用：`provides` 里有 `host.` 开头的；`provides` 不空、`uses` 里又有不是 `host.` 开头的（提供能力的插件不能再用别的插件）；名字不合规则。
- 你放进来的插件，启用时确认框会写「会用：…」「会给别的插件提供：…」。人同意的那份 `uses` 存进启用记录。之后清单多写了一项，那一项在下一代回 `denied`，插件管理里显示「清单改过，要重新启用」。
- 一代进程起来时主程序记下这一代的清单，这一代都按它查。同一代里改清单不算数。

### 用别人的（使用方）

```json
{"t":"call","id":5,"cap":"agent","to":"finyard.claude","method":"send","args":{}}
{"t":"reply","id":5,"ok":{}}
{"t":"sub","id":6,"cap":"agent","to":"finyard.claude","method":"conv","args":{}}
{"t":"reply","id":6,"ok":{}}
{"t":"event","sub":6,"name":"items","data":{}}
{"t":"unsub","sub":6}
{"t":"unsub","sub":6,"reason":"down"}
{"t":"peer","id":"finyard.claude","name":"Claude Code","caps":["agent"],"state":"up"}
```

- `call` 带 `to` 是调插件，不带是调主程序。`sub` 是订阅：回 `ok` 就接通了，之后的事件带 `"sub":<你的 id>`。`id` 和 `call` 用同一个号段。
- 你发的 `unsub` 没有回答。没接通的订阅也可以撤，撤了回 `err` `cancelled`。
- 主程序发的 `unsub` 是订阅断了，`reason`：`down`（提供方这一代结束了）、`slow`（你读得太慢）、`bad`（提供方发了不合规则的字），或者提供方自己写的。
- `peer`：握手完，你 `uses` 的每个能力、每个提供方各一条；之后它换了一档再来一条。`state`：`up` 在跑、`stuck` 没响应（订阅不断）、`down` 在重启或出错、`off` 停着、`gone` 不在了。经过 `down`、`off`、`gone` 再回到 `up`，是换了一代：自己重新订阅，主程序不替你订。
- 错误码：`denied`、`no_provider`、`down`、`busy`、`slow`、`timeout`（提供方 60 秒没回）、`cancelled`、`too_large`、`bad_args`、`bad_reply`，别的是提供方自己回的。

### 给别人用（提供方）

```json
{"t":"serve","id":88,"from":"finyard.chat","cap":"agent","method":"send","args":{}}
{"t":"serve","id":89,"from":"finyard.chat","cap":"agent","method":"conv","args":{},"sub":true}
{"t":"served","id":88,"ok":{}}
{"t":"emit","sub":89,"name":"items","data":{}}
{"t":"unsub","sub":89,"reason":"no_conv"}
{"t":"unsub","sub":89,"reason":"consumer"}
```

- 号是主程序编的，和使用方的不是一个。`from` 是主程序按管道认的，可以信。
- 每个 `serve` 回一条 `served`。订阅回 `ok` 就是接了，之后才能 `emit`；回 `ok` 之前 `emit` 的丢掉，回你 `warn` `sub`。
- 主程序发来的 `unsub`：`consumer`（使用方不要了）、`gone`（使用方这一代结束了）、`timeout`（你 60 秒没回这个订阅）、`too_large`、`slow`、`bad`。**收到一个号的 `unsub`，不管回没回过 `served`，这个订阅都没了**，不要再留它的状态。
- 使用方这一代结束了，它的普通调用你照样做完，回的 `served` 主程序丢掉。

### 规矩

- `method`、事件名、`reason`、`err.code`：小写字母、数字、`.`、`-`、`_`，最长 64。不合规则：使用方发的回 `bad_args`；提供方发的丢掉、回 `warn` `type`，那个调用给使用方回 `bad_reply`，订阅两边都断，`reason` 是 `bad`。
- 同一个提供方发给同一个使用方的 `reply`、`event`、`unsub` 按发出的先后到；订阅的 `reply` 一定在它第一条事件前面。这几种和你自己的 `set`、`list` 之间不保证先后。
- 回 `hello` 之前不要发这几种：主程序丢掉，回 `warn` `early`。回完 `hello` 马上发的不算早：主程序等握手有了结论再转。

## 心跳和收尾

```json
{"t":"ping","n":42}
{"t":"pong","n":42}
{"t":"bye"}
```

- 主程序每秒发一次 `ping`，你回同一个 `n` 的 `pong`。
- `bye`：要收掉你了。1 秒内自己退出。1 秒后还在，主程序发 `SIGTERM`；再 1 秒后强杀你和你的整个进程组。
- 标准输入读到结尾：马上退出。

## 上限

这些数也在 `hello` 的 `limits` 里，以那里为准。

| `limits` 里的键 | 值 | 是什么 | 超了怎么样 |
|---|---|---|---|
| `line_bytes` | 1 MiB | 你发的一行，含换行 | 整行丢掉，回 `warn` `line` |
| `value_bytes` | 1000 KiB | 一个属性的当前值（JSON 字节） | 那条丢掉，回 `warn` `range` |
| `view_bytes` | 4 MiB | 一个视图全部属性的当前值 | 同上 |
| `list_rows` | 2000 | 一张列表的行数，嵌着的数组各层相加 | 同上 |
| `inbox_msgs`、`inbox_bytes` | 1024 条、8 MiB | 你发来、主程序还没处理的 | 结束你的进程：「发得太多」 |
| `inbox_total_bytes` | 32 MiB | 全部插件合起来 | 结束最多的那个 |
| `rate_per_sec`、`rate_burst` | 每秒 2000 条，一下子最多 4000 条 | 你发的速率 | 结束你的进程：「发得太多」 |
| `outbox_msgs`、`outbox_bytes` | 128 条、1 MiB | 主程序要发给你、你还没读的 | 结束你的进程：「不读输入」 |
| `host_line_bytes` | 256 KiB | 主程序发给你的一条 | 主程序保证不超 |
| `calls` | 16 | 同时在等回包的 `call` | 第 17 个回 `err.code = "busy"` |
| `confirms_per_view` | 1 | 每个视图同时开着的确认框 | 回 `answer:null, reason:"busy"` |
| `notify_per_10s` | 5 | 每 10 秒的通知条 | 回 `warn` `busy` |
| `stderr_line_bytes` | 8 KiB | 标准错误一行 | 截断 |

插件给插件的上限（不在 `limits` 里）：

| 是什么 | 值 | 超了怎么样 |
|---|---|---|
| 一条里的内容（`args`、`ok`、`err`、`data`，JSON 字节） | 192 KiB | 使用方发的回 `too_large`；提供方回的，使用方收到 `too_large`、提供方收到 `warn` `too_large`；`emit` 的丢掉、回 `warn` `too_large` |
| 同时在等回包的 `call`、还没接通的 `sub` | 16，和调主程序的共用 | `busy` |
| 订阅（含还没接通的） | 32 | `busy` |
| 提供方同时还没回的 `serve`（各个使用方加起来） | 64 | `busy` |
| 主程序等提供方回 | 60 秒 | 使用方 `timeout`；订阅的，提供方收到 `unsub timeout` |
| 转发要的对方发出队列 | 不到 64 条、加上这一条不到 512 KiB | `call`、`sub` 回 `busy`；`served` 转不回去，使用方收到 `slow`；事件转不过去，订阅两边都 `slow` 断。都不结束对方 |
| 转发产生的小消息（`unsub`、`peer`、小的 `err`、`warn`），还没写出去的 | 每个插件 1024 条、256 KiB，不算在 `outbox_msgs`、`outbox_bytes` 里 | 结束那个插件：「不读输入」 |

`emit` 算在你自己的速率里；交给主程序、还没处理完的这几种算在你的 `inbox_msgs`、`inbox_bytes` 里。

不在 `limits` 里、只管界面文件的上限：

| 是什么 | 值 | 超了怎么样 |
|---|---|---|
| 每个界面文件的嵌套深度 | 128 层 | 「界面文件有错」，带文件、行、列；不交给语法分析，你的进程不起 |
| 每个界面文件的语法树深度 | 1024 层 | 同上。上一条过了的文件到不了这里，是保险 |
| 组件一个引用一个，最长多少层 | 64 层 | 「界面文件有错」，带最长那条链顶上那个组件的文件、行、列；不交给编译器，你的进程不起 |
| 组件全部展开以后一共多少个元件 | 65536 个 | 同上 |

后两条把你的插件读进来的全部界面文件放在一起算：`component B inherits A { }`、在 B 里放一个 `A { }`，都算 B 引用 A，B 比 A 多一层。
`import { A as X }` 改了名、`export { A as B }` 改名导出、`export { B as C } from "…"` 和 `export * from "…"` 转手，都照 Slint 的规矩认到原来那个组件；
名字里的 `_` 和 `-` 当成同一个字（Slint 就是这么认的）。认不出来的引用当成自带元件算。
同一个文件里同名的组件定义两次、组件绕一圈引用回自己，直接算「界面文件有错」（Slint 对前一种只警告、后一个顶掉前一个；这里不收）。元件数是每个组件里每个元件展开以后的个数加起来：一层里放两个上一层，每多一层翻一倍。
`for`、`if` 里的元件按一个算（运行时才知道几个）。自带元件、元件库的元件算 1 个、0 层。
为什么要管：Slint 的编译器展开组件是递归的，实测一个套一个 1000 层要编 11 秒、2000 层 90 秒；一层放两个的 20 层（约 100 万个元件）要 1.7 秒、600 MB 内存。这期间主程序的界面整个不动。
到上限时编译在 0.1 秒以内（发行版）。正常写法远到不了。

嵌套深度怎么数：从头往后数，每遇到下面这些加一层，关上就减回去。字符串和注释里的字不算。
- 括号：`{`、`(`、`[`，以及字符串里的 `\{ … }`；
- 同一段表达式里的条件式的 `?`、运算符（`+ - * / ! && || == != < > <= >=`）、`.`、紧跟在式子后面的 `(`、`[`（调用、取下标）。这些到 `;`、`,` 或者这层括号关上就清零。

为什么也数运算符：Slint 的语法分析是递归的，`a ? b : c ? d : …`、一串 `- - - 1`、`1 + 1 + …` 连着写几千个，主程序的栈就会撑爆（实测几十 KB 的文件就够）。

正常写法远到不了：元件一层套一层大多不过十几层；`width: root.width - Theme.unit * 3 - pad * 2;` 这一句只算 6 层（`.` 两个、`-` 两个、`*` 两个），写完分号就清零。主程序自己的界面文件、元件库、两个内置插件都照这个数查过，都过。

清单 `plugin.toml` 的上限：必须是普通文件（软链接解开以后），最大 64 KiB。管道、设备文件、超过 64 KiB 的，插件管理里都标「清单有错」，主程序不读它。

主程序自己的 `settings.json`、`layout.json` 的上限：同样必须是普通文件，最大 1 MiB（正常的只有几 KB）。管道、设备文件、超过 1 MiB 的，都算「读不出来」：原文件改名留底成 `<名>.bad-<时间>`，这次用默认值并弹一条通知。读的时候也按上限截断，打开以后文件再变也不会多读。

进程被结束后，主程序会自动重启你（1 分钟内第 3 次就不再重启，标「出错」）。重启后一切从 `hello` 重来，视图编号全换。

## 主程序管不住的

写插件的人要知道：

- **你的界面文件在主程序里跑。** 它不在你的进程里，是主程序读进来、在主程序自己的界面线程上画的。
- **主程序把它当成可以信的东西。** 人点了启用，就是信这个插件，和信你的程序一样。
- **已经挡住的：**
  - 上面「界面文件里不准用的内置元件」那张表，名字后面加注释也挡；
  - 嵌套太深、组件一个引用一个太长、组件展开以后元件太多（见「上限」最后一张表）；
  - 画很大的直角矩形（宽或高超过 32767 个物理像素）：主程序带了一份补丁版 Slint 渲染器（见 `third_party/README.md`），不再崩溃；同样高的 0 度（竖向）线性渐变也不再崩溃，颜色可能存在轻微偏差；
  - 原有约束：只准从 `@finyard` 和插件自身文件夹导入、不准导入字体和图片、界面文件总大小不超过 512 KB、禁止 Slint 实验特性、`Main` 须直接继承 `FocusScope`。
- **没挡住的（插件写入后可能影响主程序稳定性）：**
  - `for` 配一个很大的数（比如 `for i in Bridge.n`，再把 `n` 设成一百万）：主程序会造出上百万个元件，卡住。
  - 很大的带角度线性渐变：渲染器里仍有一处 32 位乘法可能溢出。
  - 组件引用链检查为独立静态实现，与 Slint 编译器存在两处细微差异：同一导出名既在本文件导出又从别的文件重导出时判定优先级不同；大量多层 `export * from` 转手可能占用较多检查内存。正常写法不会触发。

## Rust 小库

完整的例子是内置的示例插件：程序 `crates/finyard-plugins/src/bin/example.rs`，界面文件和清单在 `plugins/example/`。输入框、按钮、通知条、1000 行的列表、动静条、定时做事都有，注释写了每一段为什么这样写，写插件可以照着抄。

最小的插件（`crates/finyard-plugin/examples/minimal.rs`）：

```rust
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
```

- `App::new` 要在 `main` 里第一个调：它接管标准输入输出。
- `on_open` 返回后，小库自己发 `view_ready`。
- `set`、`list_reset`、`list_row` 发之前先查上限，超了当场返回错误，不发出去。往没开着的视图发也当场返回错误。
- `set_all`、`list_reset_all`：发给所有开着的视图。
- 别的线程要发消息：`App::sender()` 拿一个能复制的把手。
- 处理函数里的 `cx.call` 等回包时照常回 `pong`；期间到的回调等消息排着，处理函数返回后按顺序处理。输入结束或收到 `bye`，它马上返回 `Closed`。
- 别的线程上用 `Sender` 的 `call`：只等回包，输入结束时同样马上返回 `Closed`。
- 不想在处理函数里等回包：用 `cx.call_then(cap, method, args, then)`。发出去马上返回，处理函数照常返回；
  回包到了，主循环在同一个线程上调 `then(状态, cx, 结果)`。10 秒没到调 `then` 时给 `Err(Timeout)`；
  自己定超时用 `call_then_timeout`。等的期间别的消息照常处理。
- 定时做事：`App::every(间隔, |状态, cx| …)`。握手以后每隔这么久在主循环里调一次，和别的处理函数同一个线程，不会同时跑。

```rust
App::new(State::default())
    .every(Duration::from_secs(5), |s, cx| {
        cx.call_then("host.plugins", "list", json!({}), |s, cx, r| {
            s.list = r?;
            cx.set_all("count", s.list.as_array().map_or(0, |a| a.len()))
        })?;
        Ok(())
    })
    .run();
```

### 插件给插件、文件夹选择框

用别的插件：`cx.call_to(to, cap, method, args)`（等，默认 10 秒）、`cx.call_to_then(…, |状态, 把手, 结果| …)`（不等，有界面的插件用这个）、`cx.sub(to, cap, method, args)`（等到接通，返回订阅的号；等超时了小库自己发 `unsub`，和 `cx.unsub` 一样，已经收进来还没交的事件、断开都丢掉）、`cx.sub_then(to, cap, method, args, |状态, 把手, 结果| …)`（不等的订阅，接通了或到点了主循环调它，结果是订阅的号）、`cx.unsub(号)`（之后不再收到这个订阅的事件、也不调 `on_unsub`，已经收进来还没交的也丢掉）；`.on_sub_event(|状态, 把手, 号, 名字, 数据| …)`、`.on_unsub(|状态, 把手, 号, 原因| …)`、`.on_peer(|状态, 把手, peer| …)`。
小库收进来、还没处理的订阅事件最多 1024 条、8 MiB，超了断那个订阅、调 `on_unsub`，原因 `slow`；全部攒着的消息到 4096 条或 32 MiB，读线程停下不读。

提供能力：`.serve(cap, |状态, 把手, req| Serve::Now(结果) 或 Serve::Later)`；之后任何线程用 `sender.served(号, 结果)`、`sender.emit(号, 名字, 数据)`、`sender.end_sub(号, 原因)`。名字不合规则、内容超 192 KiB 当场返回错误；一个号只回第一次。

列表往后加：`cx.list_append(view, name, rows)`。

文件夹选择框：`cx.pick_folder(view, 标题, Some(从哪开始), |状态, 把手, 结果| …)`。不等：发出去就返回 `req`，有回答了主循环调它。结果是 `Ok(路径)`，或者 `Err(原因)`：`cancel`、`busy`、`view_closed`、`invalid`。
