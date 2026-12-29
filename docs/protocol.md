# finyard 插件协议（版本 1）

给用别的语言写插件的人看。Rust 插件直接用 `crates/finyard-plugin` 里的小库，它替你守下面的规矩。

## 界面怎么带

插件的界面统一走**声明式 JSON**：用 JSON 说明要显示什么，由 GPUI + GPUI Kit 主程序直接绘制。清单里写 `[ui]` 和 `mode = "declarative"`，内置插件与第三方插件走完全一致的路径。写法、节点与上限见 [decl-ui.md](decl-ui.md)。

- 主程序已全面切换为声明式界面与 GPUI 原生组件，不再支持外部界面模板文件：清单 `[ui]` 若包含 `file` 会被标记为「清单有错」，不能启用、不起进程，并提示改用 `mode = "declarative"` 或删除 `[ui]` 作为纯能力插件。
- 没有界面的插件（提供能力 `provides`、使用能力 `uses`、收发 `call`/`sub`）与纯数据主题插件不受影响。

## 通道

- 插件是一个进程，由主程序起。
- 主程序发给插件：插件的**标准输入**。
- 插件发给主程序：插件的**标准输出**。
- **标准错误是日志**。主程序把它写进 `logs/plugins/<插件 id>.log`。一行最多 8 KB，多的截掉。
- 每行一个 JSON 对象，UTF-8，以 `\n` 结尾。JSON 里不能有裸换行。
- 每条消息都有 `"t"`，说它是哪种。
- 你是谁，主程序按管道认，不看消息里写的任何 id。

起插件时主程序给的环境变量：`FINYARD_PLUGIN_ID`、`FINYARD_PLUGIN_DIR`、`FINYARD_DATA_DIR`（插件自己存东西的目录）、`FINYARD_PROTOCOL=1`、`FINYARD_CHAN=3`（见下一节）。工作目录是插件文件夹。

### 递描述符的通道（3 号）

有些消息要连同一个描述符一起给你（共享内存、一条连接）。这些走 3 号，不走标准输入。

- 起你的时候 3 号是一个本机的数据报套接字（`AF_UNIX`、`SOCK_DGRAM`），环境变量 `FINYARD_CHAN=3`。没有这个变量时 3 号不是通道，不要碰它。
- 一条数据报 = 一条完整的 JSON 消息（和标准输入里的一行一样，不带换行）+ 恰好一个描述符（`SCM_RIGHTS`）。两样一起到。一条最多 8 KiB。
- 通道上只来这几种：`serve`、`reply`（带连接的，见「转交连接」）、`canvas_buf`（画布的共享内存）。消息自己带齐了要的字段，按字段认，认不出就关掉描述符。
- 通道上的消息和标准输入上的不保证先后。
- 你只收、不往通道里写。主程序结束、你的标准输入读到结尾，照样是退出的信号；通道读到什么都不算。
- 启动后第一件事（在复制标准输入输出之前）：核对 3 号确实是本机的数据报套接字，复制到带「执行时关闭」的新号上（`fcntl(3, F_DUPFD_CLOEXEC, 4)`），关掉 3 号，从环境里删掉 `FINYARD_CHAN`。核对不过：写一行日志，关掉 3 号，当没有通道。
- 收（`recvmsg`）：缓冲给 8 KiB 加几个描述符的控制区。收到马上给每个描述符设「执行时关闭」（macOS 没有 `MSG_CMSG_CLOEXEC`）。被截断（`MSG_TRUNC`、`MSG_CTRUNC`）、描述符不是恰好一个、JSON 解不开、`t` 不是上面那几种：收到的描述符全关掉，写日志，接着收下一条。
- 收到描述符和设上「执行时关闭」之间有一个很小的空当。这时你别的线程正好起子进程，子进程会多拿到这个描述符。用了画布、转交连接的插件起子进程时，在子进程 exec 之前关掉 3 号以后没带「执行时关闭」的描述符（Rust 小库的 `close_leaked_fds`，见「Rust 小库」）。
- 主程序那头满了（你不收）时，它当场知道递不过去，不会因此结束你；画布按需重新申请共享内存段。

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

关的时候愿意被问（下面「关之前问一声」）的多带 `"close_check":true`。

- `protocol` 是协议版本，现在是 `1`。主程序只认 `1`。
- 主程序发来的 `protocol` 你不认识：照样回你自己的版本，然后退出。主程序会标「出错」，写明双方版本。
- `sdk`：你用的库叫什么、什么版本，只用来看日志。
- `theme`：当前主题的全部值，一个平铺的 JSON 对象：颜色是 `"#RRGGBB"` 字符串，字号、尺寸是数值，字体名是字符串，`dark` 是布尔值（键名参见内置主题插件 `plugins/light/theme.toml`）。
- `limits`：下面「上限」那张表的数。

## 视图

你的插件每放进一个分区，就是一个视图。主程序给每个视图一个编号，一次运行里不重复用。同一个插件开两个分区，就是两个视图，数据要不要共用你自己定。

主程序发的：

```json
{"t":"view_open","view":7,"w":600,"h":400,"pane":"k7q2ab90-3","context":{"mode":"workbench"}}
{"t":"view_resize","view":7,"w":640,"h":400}
{"t":"view_close","view":7}
```

- 宽高是逻辑像素。
- `context`（可选）：固定工作台壳层为视图传入的初始上下文对象（例如左侧边栏 `{"mode":"sidebar"}`、主对话 `{"mode":"workbench"}`、代理管理 `{"mode":"agents"}`、终端 `{"wt_id":"…","cwd":"…"}`）；已打开视图的后续上下文更新通过保留回调 `_host_context`（`{"t":"cb","view":7,"name":"_host_context","args":[{…}]}`）定向推送，不认识的插件静默忽略。
- 内置声明式插件可发送 `{"t":"navigate","action":"…","payload":{…}}` 请求固定工作台主壳切换工作区、打开会话、新建会话、切入代理管理或同步默认代理/空闲回收策略；未授权或未知动作由主壳忽略。
- `pane`：这个视图在哪一块分区，「布局号-分区号」。想按分区记东西（比如终端每一块各自的会话）就用它当键：
  - 同一块分区换了别的插件、再换回来，号不变；退出再开也不变。关掉的分区的号不再给别的分区用。
  - 布局文件坏了、重建了，布局号会换，旧的号就对不上了：当成新分区。
  - 老的主程序不带 `pane`：当成「不记这一块」。
- 收到 `view_open`、把初始数据发完后，回 `{"t":"view_ready","view":7}`。
- `view_close` 之后别再往这个视图发东西，发了会被丢掉。
- 插件重启后，视图编号全换新的。

## 属性、列表、回调

> `set` 和界面文件只有内置插件能用，不承诺稳定，见「界面怎么带」。`list`、`cb`、`warn` 声明式界面也用，谁的插件都能用：
> `list` 的 `name` 写树里那段消息流（`feed`）的 `key`，一行是一个节点，见 [decl-ui.md](decl-ui.md) 的「消息流」。

带界面文件的，属性和回调都声明在你界面文件的 `export global Bridge` 里。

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

列表往后加：`{"t":"list","view":7,"name":"rows","append":[{…},{…}]}`。核对照换整张（消息流也是这几条，行里嵌着的节点每个算一行；样子不对的行降级画，不整条丢）：每一行的类型对，加完以后各层行数不超过 2000、这个属性不超过 1000 KiB、这个视图不超过 4 MiB。有一处不对整条丢掉，回 `warn`。

## 像素画布

终端这类要自己画像素的插件用画布。像素经共享内存交给主程序，不走 JSON。

声明式界面在树里放一个 `canvas` 节点，它的 `key` 就是下面每条消息里的 `name`；键盘、鼠标、滚轮、焦点、复制、粘贴事件参数如下（坐标均为物理像素，末尾附带画布的 `key`，详见 [decl-ui.md](decl-ui.md) 的「画布」）：

| 事件 | 说明 |
|---|---|
| `key(键, ctrl, alt, shift, meta, 画布)` | 回车、退格、Tab、Esc、方向、Home、End、PageUp、PageDown、Insert、Delete、F1 到 F12 发键名（`enter`、`backspace`、`tab`、`backtab`、`escape`、`up`、`down`、`left`、`right`、`home`、`end`、`pageup`、`pagedown`、`insert`、`delete`、`f1`…`f12`）；带 Ctrl 的键发对应字符（Ctrl+C 为 `"c"`，`ctrl` 为 true）。`ctrl` 是 Control 键，不是 ⌘ |
| `text(字, 画布)` | 普通字符与输入法上屏文本。单次最多 1024 个字符，超长整段丢弃 |
| `mouse(down/up/move, 键 0 左 1 中 2 右 3 其它, x, y, shift, ctrl, alt, 画布)` | `move` 仅在按键按住或画布属性 `motion = true` 时上报 |
| `wheel(dx, dy, x, y, shift, ctrl, alt, 画布)` | 滚轮事件 |
| `focus(有没有焦点, 画布)` | 画布获得或失去焦点时上报 |
| `copy(凭条号, 画布)` / `paste(原文, 画布)` | ⌘C 与 ⌘V 由画布拦截并按「复制、粘贴」规则转发 |

- ⌘C、⌘V 由画布拦截并走剪贴板凭条/粘贴协议，不发 `key`；其余带 ⌘ 的组合键留给系统快捷键，不发给插件。
- 输入法组字中（有拼音/预编辑态），回车与退格交给输入法，不泄漏 `key`；落字后一次性发 `text`。
- 单视图最多保留 4 块画布。

**大小**：画布的大小变了（第一次开出来、分区拖大小、换了缩放倍数），主程序发：

```json
{"t":"canvas_geom","view":7,"name":"screen","w":2000,"h":1320,"scale":2.0}
```

`w`、`h` 是物理像素。宽高都大于 0、和上一次的不一样才发；100 毫秒里变了几次只发最后一次。

**要一段共享内存**：

```json
{"t":"canvas_size","view":7,"name":"screen","req":4,"w":2000,"h":1320,"row_h":34}
```

- `req` 你自己编，回答原样带回。2 秒没收到回答，用新的 `req` 再要一次。
- 限制：`1 ≤ w ≤ 16384`、`1 ≤ h ≤ 16384`、`1 ≤ row_h ≤ 1024`，条数 `⌈h / row_h⌉` 最多 2000，`w × 4 × row_h × 条数` 最多 64 MiB。不过回 `err` `bad`，分区上有通知条「画布太大，画不出来」。
- 同一块画布每秒最多 10 次，超了回 `err` `busy`。
- 内存的账：每个插件 256 MiB、全部插件 512 MiB，按换段时最坏的峰值估（一块 64 MiB 的画布换同样大小的段是 4 份 = 256 MiB）。超了回 `err` `busy`，旧段照旧能用。

成功的回答经 3 号通道来，带着共享内存的描述符：

```json
{"t":"canvas_buf","view":7,"name":"screen","req":4,"buf":2,"w":2000,"h":1320,"row_h":34,"rows":39}
```

失败的经标准输入来：`{"t":"canvas_buf","view":7,"name":"screen","req":4,"err":"bad","text":"h 要在 1 到 16384 之间"}`（`err` 是 `bad` 或 `busy`）。

段里每个像素 4 字节，顺序 R、G、B、A，不预乘透明度。第 k 条从 `k × w × 4 × row_h` 字节开始，一条挨一条，最后一条在内存里也是整条高（显示时只贴剩下的高）。段的大小定了，你截不短、加不长（`ftruncate` 回 `EINVAL`）。要了新段，旧段从此不认。

**一帧**：

```json
{"t":"canvas_frame","view":7,"name":"screen","buf":2,"seq":118,"rows":[3,4,38],"set":{"cursor-x":120,"cursor-y":102}}
```

- `rows`：这一帧画了的条号，不空、不重复、最多 2000 个。没画过的条是透明的（显示底色）。
- `set`：和画面一起变的属性，最多 8 项。支持 `cursor-x`、`cursor-y`、`cursor-h`、`motion` 四项（键名中 `-` 与 `_` 等价）。整批核对：归一化后重名或任一项类型不对，整帧丢弃。
- `seq` 每块画布要一直变大。`view`、`buf`、`seq` 是 0 到 2^53 的整数，`name` 最多 64 字节。这几样认不出（缺、类型不对、`seq` 不比上一个大）：只回 `warn` `canvas`，没有下面的回答。
- 这一帧走得比 `set`、`list` 快，两种之间不保证先后。要和画面一起变的属性放进 `set`。

每个认得出的帧都有正好一个回答（你这一代结束了就没有）：

```json
{"t":"canvas_ack","view":7,"name":"screen","buf":2,"seq":118,"ok":true}
{"t":"canvas_ack","view":7,"name":"screen","buf":2,"seq":119,"ok":false,"why":"stale"}
```

`why`：`bad`（条号越界、`rows`、`set` 不对、`name` 不是这个界面里的画布）、`busy`（上一帧还没回答、这一秒拷了超过 2 GiB）、`stale`（不是当前段）、`closed`（视图关了）。

- 收到 `canvas_ack` 之前不要写这段内存、不要发下一帧。你不守，最坏是自己的画面花了。
- 等 1 秒还没有 `canvas_ack`：这一段不要再写，用新的 `req` 要一段新的，在新段里整屏重画。
- 有画布的视图要每块画布当前段有一帧回了 `ok:true`（或者要段回了 `bad`）才算「好了」。没出帧之前画布显示主题的底色。

**复制、粘贴**：
- 声明式界面的按钮也能要凭条：事件参数里写 `{"clip": true}`，发出来时换成凭条号，往下和 ⌘C 一样。
- 人在画布里按 ⌘C：主程序发 `copy(凭条号, 画布)`。插件把选中的字连同该凭条号发回：`{"t":"clip","view":7,"token":41,"text":"…"}`，主程序写入剪贴板。凭条无效（缺失、已用、超时 2 秒、视图失焦或已被新凭条覆盖）时回 `warn` `denied`，剪贴板不动。
- 人按 ⌘V：主程序读剪贴板，发一次 `paste(原文, 画布)`，换行原样保留，不另发 `text`。整行超过 256 KiB 则不发，分区弹通知条「粘贴的内容太长，没贴进去」。
- 你不能经主程序读剪贴板，也不能不经人按 ⌘C 就经主程序写。

## 关之前问一声

你的视图里有东西在跑、关了会丢（终端里有程序在跑），可以让主程序关之前问你。`hello` 里带 `"close_check":true`，主程序要关你的视图（点分区的 ×、把分区换成别的插件、退出 finyard）时发：

```json
{"t":"close_check","view":7,"req":12}
```

你当场回：

```json
{"t":"close_guard","view":7,"req":12,"text":"里面还在跑 top，关掉会结束它。","state":"s3-4127"}
{"t":"close_guard","view":7,"req":12,"text":null}
{"t":"close_guard","view":7,"req":12,"text":null,"unknown":true}
```

- `text` 是 `null`：这一刻没有在跑的，直接关。有一句：主程序弹确认框，正文就是这一句（最多 200 字）。`unknown`：查不出，主程序照样问，正文「查不出里面有没有程序在跑，关掉可能会结束它。」
- `state` 是你自己的记号（最多 64 字节），说的是问的这一刻里面是什么。人答了「关掉」以后主程序再问一次：还是 `null`、或者 `state` 和框上那次一样，才关；不一样就重新弹框。
- 主程序等 500 毫秒。没回、格式不对：照样弹框，正文「插件没回话，关掉可能会结束里面在跑的程序。」
- 退出时几块一起问，框在窗口中间，列出哪几块；⌘Q 和点窗口的关闭按钮一样。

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

## 选择框（文件夹、文件）

请主程序弹系统的选择框：

```json
{"t":"pick","req":18,"view":7,"kind":"folder","title":"选一个文件夹","start":"/path/to/dir"}
```

主程序回：

```json
{"t":"pick_result","req":18,"path":"/path/to/proj"}
{"t":"pick_result","req":18,"path":null,"reason":"cancel"}
```

- `req` 你自己编，和确认框一样。`view` 必须是这一代开着的视图。
- `kind`：
  - `folder`：只能选文件夹，不能新建。
  - `file`：只能选一个文件，不能选文件夹、不能新建文件夹；应用包这类目录当成文件夹，选不了。拿到路径以后，文件可能已经挪走、换了类型：读的时候照读文件出错处理，不拿选择框的结果当保证。
- `title` 是框里的一行说明，最多 200 字。`start` 可以不给，是从哪个文件夹开始看。
- 每个 `pick` 都有一个回答，除非你这一代已经结束了：
  - 选了：`path` 是选的文件夹或文件。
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
- 常见的 `err.code`：`denied` 没权限，`unknown_cap` 没有这项能力，`unknown_method` 没有这个方法，`busy` 同时在等的太多，`timeout` 主程序办事超过 5 秒，`too_large` 回包太大。
- 你这边也要设超时，别永远等。Rust 小库默认 10 秒，可以设 1 到 60 秒。超时之后才到的同 `id` 回包，丢掉。
- **等回包的时候照常回 `pong`。** 等主程序不算卡住。这段时间到的别的消息先排着，等你手上这件事办完再按顺序处理。
- 等回包的时候标准输入读到结尾，或收到 `bye`：别等了，马上当失败处理，然后退出。
- 调过 `watch` 之后，主程序会发事件：

```json
{"t":"event","cap":"host.plugins","name":"changed","data":{}}
```

核心的能力有 5 项：`host.plugins`、`host.procs`、`host.worktree`、`host.needs`、`host.coord`，谁能调见下面「核心能力一览」。调别的插件提供的能力，见「插件给插件」。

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

`list` 每一项的字段：`key`（`b/<文件夹>` 内置、`u/<文件夹>` 用户的）、`id`、`dir`、`path`（插件文件夹的完整路径）、`source`（`builtin`、`user`）、`kind`（`ui`、`process`、`data`）、`name`、`version`、`description`、`author`、`theme`（是不是主题插件）、`keep`（清单是否写了 `detached = "keep"`）、`in_use`（是不是正在用的那套主题）、`fixed`（是不是固定的插件）、`provides`（提供的能力列表）、`uses`（使用的能力列表）、`used_by`（当前依赖它的已启用插件 ID 列表）、`uses_changed`（用户插件清单是否新增了未确认的 `uses`）、`state`、`reason`、`state_since_unix_ms`、`generation`、`pid`、`mem`（字节，没有进程是 `null`）、`copy`、`ask`。

- `copy`：「这一份」的记号，一串 16 位的十六进制。列表的键、文件夹路径、读出来的清单内容，变了哪一样它都变。每次主程序启动重新算，不要存下来跨次用。
- `ask`：启用前要不要先问人。用户目录中新发现（`discovered`）或清单新增了 `uses` 能力的插件会返回 `{"title":…,"text":…}`，界面照此弹确认框（按钮「启用」「取消」）；其余情况为 `null`，可直接启用。是否询问统一由主程序判断。

`state` 的值：`discovered`、`stopped`、`manifest_error`、`duplicate`、`starting`、`running`、`unresponsive`、`error`、`gone`、`enabled`。在跑的插件清单变坏了，列表里只有一份 `manifest_error`，`id` 照启用记录填。

`changed` 事件的 `data` 有三种：
- 一个插件的记录，和 `list` 里的一样，不带 `mem`；
- `{"key":…,"removed":true}`：这一项从列表里没了；
- `{"health":{"items":[…]}}`：主程序自己的毛病变了，和 `health` 的回包一样。

`health` 的每一项：`{"kind":…,"text":…,"since_unix_ms":…,"count":…}`。平时是空数组。`kind` 有五种：
- `watch`：插件目录监听失效。恢复了就没有这一项。
- `watcher`：看门进程不再起，主程序被强杀时在跑的插件收不掉。
- `thread_stuck`：有线程 3 秒没结束，`count` 是次数。
- `reap`：收插件进程时列进程失败、发信号失败、没权限、根身份不符，`count` 是次数。
- `track`：跟插件的后代时出了岔子：这一代挂不上监听（这一代不跟，照第 1 步只收进程组）、表满了、补扫超了每秒 50 次、列进程失败、这一代结束时有后代没收掉。`text` 是最近一次的，`count` 是次数。
后四种这次运行里只增不减。

### `host.procs` 的方法

主程序一直跟着你的进程起的每一个后代（见下面「你起的进程」），这一项让你在自己的进程还在跑时，要主程序马上收掉某个子进程留下的后代。

| 方法 | `args` | `ok` |
|---|---|---|
| `reap` | `{"pid":…,"uid":…}` | `{"reaped":N,"failed":M}` |

```json
{"t":"call","id":9,"cap":"host.procs","method":"reap","args":{"pid":12345,"uid":2158314}}
```

- `pid` 是你起的那个子进程的进程号，`uid` 是它的唯一编号：起它时趁它活着记下（Rust 小库的 `finyard_plugin::proc_uid(pid)`；别的语言用 `proc_pidinfo` 的第 17 种，取 `p_uniqueid`）。它退了以后就查不到了，所以要起了马上记。
- 收的是它的**后代**（它起的、它起的再起的……还活着的），不收它自己。它自己已经退了也行，主程序记得它。
- 只认这一代进程起的：别的插件的进程、你上一代起的，回 `err.code = "not_found"`。`pid`、`uid` 对不上的也是 `not_found`。
- 最多办 1 秒，到点按已经收了的回。`failed` 是到最后还活着的个数。
- 算进你「同时在等回包的」16 个里（见「上限」）；同一代同时只办一个，第二个回 `busy`。
- 别的错：`denied`（清单没写 `uses`，或者你放进来的插件没同意过）、`bad_args`（缺 `pid`、`uid`，或者 `pid` 不大于 1）、`unknown_method`。
- 你这一代结束了（被停用、重启、崩了），在办的不回。

## 你起的进程

主程序跟着你的进程起的每一个后代，包括自己 `setsid`、换了进程组、父进程先退出了的：
- 你这一代结束时（停用、重启、主程序正常退出、你崩了），它们和你的进程组一起收掉。
- 主程序被强杀时，看门进程按登记收掉已经脱离出去的那些。
- 不想这样（比如终端：在里面 `nohup` 起的，退出以后应该留下），在清单里写：

```toml
[process]
detached = "keep"   # 默认是 "reap"：收掉
```

  写了 `keep`，自己脱离进程组出去的后代不收（和系统终端一样），还在你进程组里的照旧收。插件管理在这样的插件详情里多写一行「退出后，它起的、自己脱离出去的后台进程会留下」。只能写 `"reap"` 或 `"keep"`，别的算清单有错。
- 跟不住的几种情况见下面「主程序管不住的」。

### 核心能力一览

| 能力 | 谁能调（都按管道认，不看消息里写的） | 做什么 |
|---|---|---|
| `host.plugins` | 内置、清单写了 `uses = ["host.plugins"]` | 管插件，见上 |
| `host.procs` | 清单写了 `uses = ["host.procs"]`（你放进来的插件要人在启用时的确认框上同意过） | 马上收掉自己起的某个子进程留下的后代，见上 |
| `host.worktree` | 清单写了 `uses = ["host.worktree"]`（你放进来的插件要人同意过） | git 工作区：列、建、看、删 |
| `host.needs` | 内置、有 `[ui]`、`provides` 为空、清单写了 `uses = ["host.needs"]` | 待处理（Needs you）：看、**回答**。人通道 |
| `host.coord` | 内置、清单写了 `uses = ["host.coord"]` | 代理之间的交办和记录。插件通道 |

不认识的能力回 `unknown_cap`，不够格回 `denied`，不认识的方法回 `unknown_method`。清单里 `provides` 不空又写了 `host.needs` 的算「清单有错」。

### `host.worktree` 的方法

核心调本机的 `git`（2.36 以上）。回包不是当场的：等 `git` 跑完，一次最多 50 秒，自己的超时设到 60 秒。同时在跑的最多 4 个，多的回 `busy`。

| 方法 | `args` | `ok` |
|---|---|---|
| `list` | `{"repo_root":…}` | `{"list":[工作区…],"truncated":…}`，主工作区在第一个，最多 100 个 |
| `create` | `{"repo_root":…,"branch":…,"base":…,"path":…}`，`base` 可以不写（`HEAD`） | 新工作区的 `status` |
| `status` | `{"worktree_path":…}` | 见下，只读 |
| `remove` | `{"repo_root":…,"path":…,"force":false}` | `{"wt_id":…,"path":…,"removed":true}`。分支留着 |

- `list` 的每一项：`wt_id`、`path`、`branch`（没有是 `null`）、`head`、`main`、`bare`、`detached`、`locked`、`prunable`。
- `status`：`wt_id`、`path`、`branch`、`head`、`detached`、`upstream`、`ahead`、`behind`、`staged`、`unstaged`、`untracked`、`conflicted`、`dirty`（后四个数有一个不是 0 就是真）。
- **`wt_id`**：`wt-` 加 16 位小写十六进制，是规范化路径（解开全部符号链接）的 64 位 FNV-1a 哈希。同一个目录经哪条路径说都是同一个号，跨进程、跨版本不变。跑代理的插件和管工作区的界面都用它，不要另存路径对照表。
- 路径：绝对路径，最长 1024 字节，不能有控制字符和 `..`。末尾的 `/`、多写的 `/` 和 `.` 先去掉再查。工作区的路径最后一段是符号链接的不收（写成 `link/`、`link/.` 也一样）；中间的符号链接先解开，之后的检查和交给 `git` 的都是解开以后的那一个。
- `create`：`path` 必须还不存在、上一级必须在、不能落在仓库的 `.git` 里。`branch` 还没有就从 `base` 新开；已经有就签出它，这时再给 `base` 回 `branch_exists`。
- `remove`：`path` 必须正好是 `repo_root` 登记的工作区之一。有没提交的改动（没跟踪的文件也算）而 `force` 不是真，回 `dirty`，什么都不删；`force` 只该在人点了确认以后带。
- `err.code`：`bad_args`、`bad_path`、`not_found`、`not_repo`、`exists`、`branch_exists`、`dirty`、`locked`、`main_worktree`、`no_git`、`git_failed`、`timeout`、`too_large`、`busy`。

### `host.needs`、`host.coord`：待处理和协调

事件流、状态、认人在核心里；卡片怎么排、记录怎么筛在插件里。三条通道互相走不通：

| 通道 | 谁 | 怎么认 | 能做什么 |
|---|---|---|---|
| 人通道 `host.needs` | 待处理的界面插件 | 按管道 | `list`、`watch`、`answer` |
| 插件通道 `host.coord` | 跑代理的提供方、界面 | 按管道 | 提供方报事实；界面看交办和记录。**没有回答类的方法** |
| 代理通道 | 外部代理，经协调工具桥 | 按核心签发的令牌 | 只有下面 6 个工具。**没有批准、回答类的工具** |

所以代理没法自己批准自己，也没法冒充人：回答只有 `host.needs` 的 `answer` 一个入口，提供方的清单写不进 `host.needs`，令牌只换得到 6 个工具。

`host.needs` 的方法：

| 方法 | `args` | `ok` |
|---|---|---|
| `list` | `{}` | `{"list":[待处理…]}`，还没了结的，先来的在前。一次装不下的先给来得早的，还差几件写在 `more` 里 |
| `watch` | `{}` | `{}`。之后有变化发 `{"t":"event","cap":"host.needs","name":"changed","data":{"rev":…,"count":…,"dropped":[…]}}`，收到就重新 `list`。`dropped` 是没答成就撤了的（`req_id`、`title`、`answered`、`reason`），告诉人一声用 |
| `answer` | `{"provider_gen":…,"agent_gen":…,"conv":…,"req_id":…,"choice":N,"note":…}`。`agent_gen` 照那件待处理里的原样带回，它没有就不写；`note` 随意；别的必须给全，多写别的键算错 | `{}` |

- **两个代次，两个名字**，整条链路上都这么叫，没有光叫 `gen` 的：
  - `provider_gen`：**提供方插件**的进程是第几代。核心数的，按管道填；
  - `agent_gen`：提供方里面那个**外部代理子进程**是第几次起的。提供方数的，同一个会话每起一次加一，插件活着期间不重复。插件没重启、子进程崩了重起或者空闲停了再拉起来，变的只有它。和 `agent` 的卡片条目、`answer` 里的 `agent_gen` 是同一个数。
- 一件待处理：`req_id`、`kind`、`provider`、`provider_gen`、`conv`、`agent_gen`、`turn_seq`、`task_id`、`anomaly`、`title`（200 字）、`text`（2000 字）、`options`（1 到 3 个，每个 40 字）、`state`、`choice`、`note`、`opened_ms`。`list` 另外带给人看的：`agent`（代理名）、`task_title`；答过还没了结的带 `sending`（正在送）、`error`（没送到的原因）、`held`（被轮数上限拦着）。
- `kind` 4 类：`permit` 权限请求、`question` 提问、`approval` 请求批准、`anomaly` 异常。
- `state`：`open` 等人答 → `answered` 答了、还没送到发起的一方（留在队列里，同一个选项可以重试）→ `closed`；`withdrawn` 是发起的一方撤了。
- `answer` 只认选项的序号，`note` 原样转交、核心不拿它判断。`provider_gen`、`agent_gen`、`conv` 有一样对不上回 `stale`（那件待处理有 `agent_gen`、回答里没带也算）；了结了、没有这件事回 `gone`；答过了要换选项回 `answered`。
- `agent_gen`：`permit` 必须有，卡片只对发它的那个子进程有意义；`question`、`approval`、`anomaly` 没有，回答不靠那个子进程还在。子进程现在是第几次起的只有提供方知道，所以核心把回答送回提供方时带上登记时的 `agent_gen`、`turn_seq`，提供方按 `agent` 的 `answer` 那条规矩再核对一遍，对不上回 `stale`、不交给代理。
- `anomaly` 的种类和给人的第一个选项。第二个是「不做了」，那件交办算失败（没送到的是下文时是「不用送了」）；交办已经了结的只有「知道了」：

| `anomaly` | 什么时候 | 第一个选项 |
|---|---|---|
| `undelivered` | 交办、下文发出 60 秒没确认送达，或者提供方说送不到 | 再送一次 |
| `unclosed_turn` | 接了活的那一轮结束了，既没交回、没上报，也没在等人、等别的代理 | 提醒它交回：送一句话叫醒它 |
| `timeout` | 过了 `reply_by_secs` 还没交回 | 再等等：重新算时间 |
| `limit` | 做满 `max_turns` 轮还没交回。会叫醒它再开一轮的东西先扣着 | 再给同样多的轮数 |
| `stuck`、`exited` | 提供方报的：很久没动静、代理进程自己退了。提供方插件、主程序重启过，做到一半的也报 `exited` | 再等等、让它接着做 |
| `escalated` | 代理调了 `escalate`。那件交办已经算失败，只有「知道了」 | |

`host.coord` 插件通道的方法。谁都能调的：

| 方法 | `args` | `ok` |
|---|---|---|
| `watch` | 提供方给 `{"backends":["pi-acp",…]}`（能起的外部代理，和 `info` 里的一样，最多 32 个；后端热重载后可重复调用同步）；界面给 `{}` | `{}`。之后有变化发 `changed`（`data` 是 `{"rev":…}`）；提供方另外会收到 `deliver`，见下 |
| `tasks` | `{}` | `{"list":[交办…]}`，新的在前，最多 200 件；装不下的写在 `more` 里。一件：`task_id`、`title`、`from`、`to`、`agent`、`worktree`、`state`、`sent_ms`、`changed_ms`、`reply_by_ms`、`turns`、`max_turns` |
| `records` | `{"since_ms":…,"until_ms":…,"task_id":…,"conv":…,"agent":…,"before":…,"max":…}`，都可以不写（`agent` 是提供方的 `id` 或者代理名，`max` 是 1 到 200，默认 50） | `{"list":[事件…],"next":…}`，新的在前。`next` 不空就拿它当 `before` 接着翻。不是当场回；同时在翻的多了回 `busy` |

`assign` 只给过得了人通道那道门的界面：人经界面交办，参数和代理的 `assign` 工具一样。

只有提供方能调的（别的插件调回 `denied`；多写的键算错，回 `bad_args`；事件流写不进去回 `io`，什么都没变，过一会儿再报）：

| 方法 | `args` | 什么时候报 |
|---|---|---|
| `need_open` | `conv`、`agent_gen`、`turn_seq`、`title`、`text`、`options`；`kind` 不写是 `permit`；和哪件交办有关可以带 `task_id` | 代理要权限。`permit` 必须带 `agent_gen`，知道是第几轮的也带上 `turn_seq`。代理给的选项多于 3 个的，提供方归成最多 3 个再报。回 `{"req_id":…}` |
| `need_open` | `{"kind":"anomaly","anomaly":"stuck"或"exited","conv":…,"text":…}` | 代理很久没动静、自己退了。挂在它手上的那件交办上，同一种报过还没了结的不重复报 |
| `need_close` | `req_id`、`reason` | 这张权限卡不用答了：在对话里答了、打断了、那一轮完了、代理子进程没了 |
| `turn_end` | `conv`、`agent_gen`、`turn_seq`、`result`（`ok`、`interrupted`、`error`） | 一轮结束，不管怎么结束的 |
| `session_end` | `conv`、`stopped` | 会话没了：令牌当场作废，它名下的权限卡、提问撤掉，交给它还没了结的算失败。`stopped` 写真的是一次性会话这一轮完了、进程停了：手上还有没完的事（交办没交回、问了人、交出去的还没下文）就都留着，等它再被叫醒；没有才算没了 |
| `delivered` | `id`、`conv`、`queued`、`turn_seq` | 收下了一份 `deliver`，写进会话了 |
| `working` | `id`、`turn_seq` | 刚才说在排队的那一份，轮到了 |
| `undelivered` | `id`、`code`、`text` | 送不到。`stale`（卡片是以前的）、`gone`、`no_conv`（没有这个会话）：再送也没用，权限卡和回答就撤掉；别的留着，给人重试 |

提供方调过 `watch` 以后，核心把要交给代理的东西发给它。没调过的收不到，交给它的 60 秒以后进待处理：

```json
{"t":"event","cap":"host.coord","name":"deliver","data":{"id":"t12:task","what":"task","conv":null,"backend":"pi-acp","cwd":"/path/to/repo","worktree":"wt-…","ephemeral":true,"task_id":"t12","text":"…","coord_env":{…}}}
```

| 键 | 有没有 | 是什么 |
|---|---|---|
| `id` | 都有 | 这一份东西的号，重发时不变 |
| `what` | 都有 | `task` 交办、`reply` 下文（对方交回了、没做成）、`answer` 人的回答、`permit` 权限卡的回答 |
| `conv` | 都有 | 送进哪个会话；`null` 是新开一个（只有 `task` 会） |
| `text` | `permit` 没有 | 原样当一句话送进去，开一轮；停着的唤醒，在忙的排队 |
| `backend`、`cwd`、`worktree`、`ephemeral` | 新开的才有 | 和 `agent` 的 `start` 一样。有 `worktree` 没有 `cwd` 的：调 `host.worktree` 的 `list`（`repo_root` 取这里的 `from_cwd`）找到目录 |
| `coord_env` | `permit` 没有 | 和 `start`、`send` 里的一样 |
| `req_id`、`choice`、`note`、`agent_gen`、`turn_seq` | `permit` | 拿第 `choice` 个选项去答 `req_id` 那张卡，先后和 `need_open` 报的 `options` 一样 |
| `task_id` | 有关的交办 | 交办号 |

- **同一个 `id` 只做一次**：没收到确认、提供方换了一代，核心会再发一遍。做过的再来，只再回一次 `delivered`，不要再送一遍。
- **先 `delivered`，再把话说给代理**：新签的令牌从 `delivered` 起才算数；交办已经不做了的，`delivered` 回 `gone`，这一句就不要说了。新开的会话必须带 `conv`。
- **会话不在的必须回 `undelivered`、`no_conv`**，不能回 `delivered`：回了核心就当送到了，那件事从此没人管。
- **`permit` 先核对再交给代理**：`agent_gen`、`turn_seq` 和那张卡、和现在的代理子进程对不上，回 `stale`；卡已经撤了回 `gone`。
- 没报成的看错误码：`denied`、`unknown_cap`、`unknown_method` 是这一版核心就不给，不用再报；`not_ready`、`io` 是一时的，隔一会儿再报，不能从此不说话。

代理通道的 6 个工具（参数不对回 `bad_args`，一次列全缺的、错的、多的。是谁只看令牌：参数里自报身份的，例如 `from`、`conv`、`provider`、`agent_gen`、`token`、`human`，不是写错，回 `denied`；令牌不对、作废了的也是 `denied`）：

| 工具 | 必须给 | 可以给 | 做什么 |
|---|---|---|---|
| `assign` | `to`、`title`、`body` | `worktree`、`reply_by_secs`、`max_turns` | 交办给另一个代理。`to` 是能起的代理名（新开一个一次性会话来做）或者已有的会话号；两家都有的写全 `<提供方>/<名字>`。`max_turns` 是对方最多做几轮（1 到 1000），到了还没交回就停下来问人，不写不限 |
| `report_result` | `task_id`、`summary` | `status`（`done`、`failed`）、`evidence` | 交回，这件交办了结 |
| `report_progress` | `task_id`、`text` | | 只记一笔，不叫醒任何人 |
| `ask` | `question` | `options`（最多 3 个）、`task_id` | 进待处理（`question`） |
| `escalate` | `reason` | `task_id` | 上报做不了；带了交办号的那件算失败了结 |
| `request_approval` | `title`、`detail` | `options`、`task_id` | 进待处理（`approval`） |

- **令牌**：`fyc1.<号>.<秘密>`。一个令牌只属于一个（提供方、它的这一代、会话），只在核心的内存里，提供方这一代结束、会话结束（`session_end`）就作废，不能换绑。核心在转发 `agent` 的 `start`、`send`，发 `deliver` 时放进 `coord_env`（见下面「`agent` 能力」）。
  新签的先待定，**提供方回了 `ok`（`deliver` 是报了 `delivered`）才生效**（新开的绑到回来的 `conv` 上）；回错、没转到、60 秒没回的当场作废。所以会话不存在时 `start`、`send` 必须回错（`no_conv`），不能回 `ok`；回了错的那一次，给的 `coord_env` 不要再用。同一个会话再要，给回同一个。
- **交办 5 态**：`sent → delivered → working → returned | failed`，只往前走，可以跳，到最后两种不再动。
- **事件流**是唯一的事实来源，交办、待处理、记录都从它推出来。一条：`seq`（从 1 起严格加一）、`ts_ms`、`kind`、`actor`、`task_id`、`req_id`、`payload`。`actor` 由核心填：`core`、`human`（经哪个插件）、`agent`（哪个提供方、`provider_gen`、哪个会话）、`plugin`（哪个插件、`provider_gen`）。
  `kind`：`task_sent`、`task_delivered`、`task_working`、`task_returned`、`task_failed`、`task_progress`、`need_opened`、`need_answered`、`need_closed`、`need_withdrawn`、`session_opened`、`session_closed`、`turn_ended`。
- **存盘**：`coord/events/<UTC 日期>.jsonl`，按天分片，只往后加，一行一个事件，一行最多 64 KiB。令牌、密钥不准进事件。
  先写盘再改内存。主程序重启时从头放一遍就是原来的状态，没送到的接着送。
- **代理通道的端点**：Unix 套接字 `<数据目录>/coord/agent.sock`（路径太长放不下就放系统临时目录里），只有本人能连。一个连接一个请求，一行 JSON：`{"token":…,"tool":…,"args":{…}}`，回 `{"ok":…}` 或 `{"err":{"code":…,"text":…}}`。
  代理不直接连它：协调工具桥 `finyard-mcp` 是一个标准输入输出的 MCP 服务，提供方起外部代理时把它挂上，`coord_env` 的两项放进它的环境变量。

## 插件给插件

一个插件可以给别的插件提供能力，别的插件可以用。主程序只当中间人：查清单、转消息、一边没了告诉另一边。

### 清单

```toml
provides = ["agent"]   # 我提供的
uses = ["agent"]       # 我要用的
```

- 能力名的写法和 `id` 一样（小写字母、数字、`.`、`-`，最长 64）。`host.` 开头的归主程序。
- 下面几种算「清单有错」，不能启用：`provides` 里有 `host.` 开头的；`provides` 不空、`uses` 里又有不是 `host.` 开头的（提供能力的插件不能再用别的插件）；名字不合规则。
- 你放进来的插件，启用时确认框会写「会用：…」「会给别的插件提供：…」。`uses` 里写的一项不漏，核心的能力（`host.` 开头的，例如 `host.worktree` 写成「新建和删除 git 工作区」）也列；只给内置插件的那几项列出来、点了启用，也还是用不了。人同意的那份 `uses` 存进启用记录。之后清单多写了一项，那一项在下一代回 `denied`，插件管理里显示「清单改过，要重新启用」。
- 一代进程起来时主程序记下这一代的清单，这一代都按它查。同一代里改清单不算数。

### 用别人的（使用方）

```json
{"t":"call","id":5,"cap":"agent","to":"finyard.acp","method":"send","args":{}}
{"t":"reply","id":5,"ok":{}}
{"t":"sub","id":6,"cap":"agent","to":"finyard.acp","method":"conv","args":{}}
{"t":"reply","id":6,"ok":{}}
{"t":"event","sub":6,"name":"items","data":{}}
{"t":"unsub","sub":6}
{"t":"unsub","sub":6,"reason":"down"}
{"t":"peer","id":"finyard.acp","name":"外部代理","caps":["agent"],"state":"up"}
```

- `call` 带 `to` 是调插件，不带是调主程序。`sub` 是订阅：回 `ok` 就接通了，之后的事件带 `"sub":<你的 id>`。`id` 和 `call` 用同一个号段。
- 你发的 `unsub` 没有回答。没接通的订阅也可以撤，撤了回 `err` `cancelled`。
- 主程序发的 `unsub` 是订阅断了，`reason`：`down`（提供方这一代结束了）、`slow`（你读得太慢）、`bad`（提供方发了不合规则的字），或者提供方自己写的。
- `peer`：握手完，你 `uses` 的每个能力、每个提供方各一条；之后它换了一档再来一条。`state`：`up` 在跑、`stuck` 没响应（订阅不断）、`down` 在重启或出错、`off` 停着、`gone` 不在了。经过 `down`、`off`、`gone` 再回到 `up`，是换了一代：自己重新订阅，主程序不替你订。
- 错误码：`denied`、`no_provider`、`down`、`busy`、`slow`、`timeout`（提供方 60 秒没回）、`cancelled`、`too_large`、`bad_args`、`bad_reply`，别的是提供方自己回的。

### 给别人用（提供方）

```json
{"t":"serve","id":88,"from":"finyard.chat","from_gen":3,"cap":"agent","method":"send","args":{}}
{"t":"serve","id":89,"from":"finyard.chat","from_gen":3,"cap":"agent","method":"conv","args":{},"sub":true}
{"t":"served","id":88,"ok":{}}
{"t":"emit","sub":89,"name":"items","data":{}}
{"t":"unsub","sub":89,"reason":"no_conv"}
{"t":"unsub","sub":89,"reason":"consumer"}
```

- 号是主程序编的，和使用方的不是一个。`from` 是主程序按管道认的，可以信。`from_gen` 是使用方这一代的代次，也是主程序填的：使用方重起以后是新的一代，按（`from`，`from_gen`）分开记它的东西。
- 每个 `serve` 回一条 `served`。订阅回 `ok` 就是接了，之后才能 `emit`；回 `ok` 之前 `emit` 的丢掉，回你 `warn` `sub`。
- 主程序发来的 `unsub`：`consumer`（使用方不要了）、`gone`（使用方这一代结束了）、`timeout`（你 60 秒没回这个订阅）、`too_large`、`slow`、`bad`。**收到一个号的 `unsub`，不管回没回过 `served`，这个订阅都没了**，不要再留它的状态。
- 使用方这一代结束了，它的普通调用你照样做完，回的 `served` 主程序丢掉。

### 转交连接

使用方要一条和提供方直接相连的字节流（终端借 SSH 的 shell 就是这样），`call` 多带 `"conn":true`：

```json
{"t":"call","id":5,"cap":"ssh.shell","to":"finyard.ssh","method":"open","args":{},"conn":true}
{"t":"serve","id":88,"from":"finyard.term","from_gen":5,"cap":"ssh.shell","method":"open","args":{},"conn":true}
{"t":"served","id":88,"ok":{"session":"s17"}}
{"t":"reply","id":5,"ok":{"session":"s17"},"conn":true}
```

- 主程序照上面的规矩查完，建一对本机的字节流套接字（`AF_UNIX`、`SOCK_STREAM`，带「执行时关闭」，往对面已经关了的写只回错误、不出 `SIGPIPE`）。一头连同 `serve` 经提供方的 3 号通道递过去，另一头在提供方回 `ok` 以后连同 `reply` 经使用方的 3 号通道递过去。主程序手里一头都不留，字节只在你们两个之间走。
- 带连接的 `serve`、`reply` 只走通道，整条最多 8 KiB；`serve` 超了回使用方 `too_large`。只有带 `to` 的 `call` 能带 `conn`：调主程序的带了回 `bad_args`；`sub` 没有这个字段。
- 提供方：处理函数里拿走连接（Rust 小库 `cx.take_fd()`），然后回。回 `err`、60 秒不回、你这一代先结束了：使用方那头主程序关掉，你读到结尾。没拿走就回 `ok`：使用方拿到的连接马上读到结尾。
- 使用方：回 `ok` 时连接和 `reply` 一起到。回包递不过去（你的通道满了）：经标准输入收到 `err` `slow`，提供方读到结尾。你在等的时候这一代结束了：主程序马上关掉你那头，提供方读到结尾。
- 交付以后哪边结束都只靠连接：一边关了（退出、崩、被杀、不要了），另一边读到结尾。主程序不另发消息。提供方读到结尾要把远端的东西明确关掉（比如 SSH 的 shell 先挂断再关），不能只丢本地的。提供方这一代结束，使用方除了读到结尾还会收到 `peer` `down`，两样谁先到不一定。
- 日志：主程序每次转交记一行「转交连接：使用方 → 提供方 能力/方法：结果 毫秒」，不记字节。

### 规矩

- `method`、事件名、`reason`、`err.code`：小写字母、数字、`.`、`-`、`_`，最长 64。不合规则：使用方发的回 `bad_args`；提供方发的丢掉、回 `warn` `type`，那个调用给使用方回 `bad_reply`，订阅两边都断，`reason` 是 `bad`。
- 同一个提供方发给同一个使用方的 `reply`、`event`、`unsub` 按发出的先后到；订阅的 `reply` 一定在它第一条事件前面。这几种和你自己的 `set`、`list` 之间不保证先后。
- 回 `hello` 之前不要发这几种：主程序丢掉，回 `warn` `early`。回完 `hello` 马上发的不算早：主程序等握手有了结论再转。

## `agent` 能力（v1.2）

跑外部代理的插件提供它（`provides = ["agent"]`），界面插件用它。类型在 `crates/finyard-plugin/src/agent.rs`。
v1.1 / v1.2 只加可选字段和可选方法：v1 的提供方不认识新字段照旧能用，v1 的使用方不带新字段照旧能调。

调用：

| 方法 | `args` | `ok` | v1.1 / v1.2 加的（都可以不写） |
|---|---|---|---|
| `start` | `{"cwd":…,"text":…}` | `{"conv":…,"qid":…}` | `worktree`、`backend`、`idle_stop_secs`、`ephemeral`、`coord_env` |
| `send` | `{"conv":…,"text":…}` | `{"queued":…,"qid":…}` | `coord_env` |
| `unqueue` | `{"conv":…,"qid":…}` | `{}` | |
| `interrupt` | `{"conv":…}` | `{}` | |
| `answer` | `{"conv":…,"req":…}` 加 `"allow":…`（权限卡）或 `"answers":[{"pick":[…]}、{"text":…}]`（选择题） | `{}` | `agent_gen`、`turn_seq` |
| `set_model` | `{"conv":…,"model":…}` | `{"model":…}` | |
| `rename` | `{"conv":…,"title":…}` | `{}` | |
| `history` | `{"conv":…,"before":…,"max":…}` | 一页条目 | |
| `list` | `{"before":…,"max":…}` | `{"list":[摘要…],"rev":…,"more":…}` | |
| `set_policy`（v1.1） | `{"conv":…,"idle_stop_secs":…,"unload_secs":…}` | `{"idle_stop_secs":…,"unload_secs":…}` | |
| `catalog`（v1.2） | `{}` | `{"default_backend":…,"path_ready":…,"registry_cached_at":…,"max_backends":32,"active_count":…,"items":[…]}` | 纯只读，绝不联网、不拉进程 |
| `refresh_catalog`（v1.2） | `{"fetch_registry":false}` | `{"fetched_registry":…,"fetch_error":…,"catalog":{…}}` | 后台单飞重扫登录 `PATH`，按需刷新注册表并热重载 |
| `install_backend`（v1.2） | `{"id":…,"allow_unverified":false}` | `{"id":…,"bin_path":…,"catalog":{…}}` | 后台经 SHA-256 校验安装官方注册表程序包并热重载 |
| `configure_backend`（v1.2） | `{"op":"set_default"\|"set_enabled"\|"upsert_custom"\|"remove_custom",…}` | `{"op":…,"default_backend":…,"catalog":{…}}` | 校验后原子写盘 `agents.json` 并热重载，旧会话不中断；`upsert_custom` 支持可选 `"preserve_env":true` 在未提交新 `env` 时保留原有密钥键 |

订阅：`sessions`（事件 `info`、`summaries`）、`conv`（事件 `items`、`delta`），`args` 里的 `since` 是上次看到的修订号。

`start` 加的字段：

| 字段 | 值 | 不写 |
|---|---|---|
| `worktree` | `host.worktree` 给的 `wt_id`。目录还是看 `cwd` | 不绑工作区 |
| `backend` | 起哪个外部代理，取自 `info` 的 `backends`，例如 `"pi-acp"`、`"freehand"` 或注册表/自定义代理 ID | 仅读取用户显式保存的 `default_backend`；未设置时返回 `no_default_backend`，绝不隐式拿列表首项或 `freehand` 顶替 |
| `idle_stop_secs` | 这个会话空闲多久停进程，1 到 86400 | 提供方的默认，900（15 分钟） |
| `ephemeral` | `true`：一次性交办，这一轮交回就停进程 | `false` |
| `coord_env` | `{"token":…,"endpoint":…}`，协调通道 | 不挂协调工具 |

- **空闲**：进程在、没在干活、没有没答的卡片、没有后台任务、没有排着的话。界面给人选的档是 5、15、30、60 分钟（300、900、1800、3600）。没有「永不停」。
- **`coord_env` 只有核心能下发**：使用方自己写在 `args` 顶层的，不管哪个方法、哪个订阅，核心转发前一律拿掉；提供方内置并且清单写了 `uses = ["host.coord"]` 的，核心才放进去。提供方只能把它交给自己起的协调工具桥（环境变量 `FINYARD_COORD_TOKEN`、`FINYARD_COORD_ENDPOINT`），不准写进日志、底账、摘要、条目，不准再发给任何插件。
- **提供方只读标准的顶层键**：`coord_env` 只认 `start`、`send` 的 `args` 顶层、名字一字不差的那一个（用 `StartExt::from_args`）。大小写不一样的（`Coord_Env`）、套在别的对象或数组里的，核心不拿掉，里面是使用方写的，不准当协调通道读。

`info` 事件加的字段：

| 字段 | 值 |
|---|---|
| `provider` | 提供方是哪一类，例如 `"acp"` |
| `backends` | 能起的外部代理，例如 `["pi-acp","freehand"]`（内置兜底 `freehand` 永远在末尾） |
| `default_backend` | 用户显式设置的默认代理名（v1.2 可选字段）；未设置时省略或为 `null` |
| `capabilities` | `{"resume":…,"set_model":…,"budget_usd":…,"choices":…,"mcp_inject":…,"idle_stop_cfg":…}`，都是布尔值，没写的算假 |

`info` 里没有 `capabilities` 的是 v1 提供方：按前四项真、后两项假算。界面照它把不支持的按钮变灰或藏起来。
`mcp_inject`：会用 `coord_env`；`idle_stop_cfg`：认 `set_policy` 和 `idle_stop_secs`。

摘要（`summaries` 事件和 `list` 的每一项）加的字段：`provider`、`backend`、`worktree`（`wt_id`）、`branch`、`state_5`、`idle_deadline_ms`（照现在这样闲下去进程几点停，Unix 毫秒；不在倒计时不带）。

| `state_5` | 意思 | 没带时照 v1 的 `state` 换 |
|---|---|---|
| `working` | 在干活 | `running`、`starting` |
| `waiting_human` | 等人：有卡片没答 | `waiting` |
| `waiting_agent` | 等别的代理：交办出去了还没交回 | （v1 没有） |
| `idle` | 进程在，闲着 | `idle` |
| `stopped` | 进程停了 | `off`、`broken`、别的 |

- **`set_policy`**：不带 `conv` 改的是提供方的默认（之后新起的会话用），带了只改那一个会话；两个时间都不写是只问不改。回的是实际生效的值。不支持的提供方回 `unsupported`（v1 提供方回的是 `bad_args`，两种都当不支持）。`unload_secs` 是进程停了以后多久把会话从内存卸掉，默认 300。
- **`answer` 的 `agent_gen`、`turn_seq`**：卡片条目里带了这两项的，回答时原样带回；带了又对不上现在这张卡（代理子进程换过、轮次过了），提供方回 `stale`，不把回答交给代理。不带不查。`agent_gen` 是代理子进程的代次，不是提供方插件的（那个叫 `provider_gen`，在 `host.needs` 和事件流里）。

当底座中存在多个 `agent` 提供方（例如内置的 `finyard.acp` 与第三方 `agent` 插件）时，使用方统一按 `peer` 发现它们，并按 `info` 的 `capabilities` 区分各自支持的能力。

## 外部记忆挂载口

可选，默认关着。finyard 自己不带记忆库，也不知道外面那一套存在哪。环境变量 `FINYARD_MEMORY_HOOK` 设成一个可执行文件的绝对路径才启用；没设、是空的就什么都不做。实现在 `crates/finyard-core/src/memory.rs`。

只有两种动作，一读一加。核心每次起一个钩子进程，标准输入给一行 JSON，最多等 5 秒：

| 动作 | 命令 | 标准输入 | 结果 |
|---|---|---|---|
| 读短摘要 | `<钩子> summary` | `{"v":1,"op":"summary","repo":…,"worktree":…,"task_id":…}`，后三项可以没有 | 标准输出是给代理看的短上下文，**只取前 2 KiB**（2048 字节，不截坏一个字） |
| 投一份草稿 | `<钩子> propose` | `{"v":1,"op":"propose","text":…,"evidence":[…],"source":…,"scope":{…}}`，整行最多 16 KiB | 退出码 0 算收下 |

- 钩子只能把草稿**追加**到自己的待审区，不能直接改正式的记忆。核心这边没有改、删的动作。
- `evidence` 至少一条、最多 20 条、每条不空；没有的不投。
- 草稿里像是带着密钥、令牌的不投，钩子不会被调。`text`、`evidence`、`source`、`scope` 的每一项都查：`sk-`、`ghp_`、`-----BEGIN `、协调令牌这类开头，`Bearer ` 后面跟着东西，名字像口令、密钥、令牌的赋值（`token=…`、`secret: …`、`"client_secret": "…"`、`密码：…`，不分大小写，中间可以有空格）。宁可多拦。
- 钩子的路径只写在本机的环境变量里，不进仓库、不进默认配置。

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
| `calls` | 16 | 同时在等回包的 `call`（调主程序的、调别的插件的、订阅还没接通的、在办的 `host.procs` `reap` 一起算） | 第 17 个回 `err.code = "busy"` |
| `confirms_per_view` | 1 | 每个视图同时开着的确认框 | 回 `answer:null, reason:"busy"` |
| `notify_per_10s` | 5 | 每 10 秒的通知条 | 回 `warn` `busy` |

画布的上限（不在 `limits` 里，上面「像素画布」）：一段 64 MiB，宽高 16384，条高 1024，2000 条；一块画布每秒 10 次 `canvas_size`；账每个插件 256 MiB、全部 512 MiB；每个插件每秒拷 2 GiB；`set` 8 项；一个界面文件 4 个 `[image]` 属性。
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

声明式界面节点、层级、文本与消息流的详细配额见 [decl-ui.md](decl-ui.md) 的「上限」。

清单 `plugin.toml` 的上限：必须是普通文件（软链接解开以后），最大 64 KiB。管道、设备文件、超过 64 KiB 的，插件管理里都标「清单有错」，主程序不读它。

主程序自己的 `settings.json`、`layout.json` 的上限：同样必须是普通文件，最大 1 MiB（正常的只有几 KB）。管道、设备文件、超过 1 MiB 的，都算「读不出来」：原文件改名留底成 `<名>.bad-<时间>`，这次用默认值并弹一条通知。读的时候也按上限截断，打开以后文件再变也不会多读。

进程被结束后，主程序会自动重启你（1 分钟内第 3 次就不再重启，标「出错」）。重启后一切从 `hello` 重来，视图编号全换。

## 主程序管不住的

写插件的人要知道：

- **跟不住的后代**（上面「你起的进程」）：
  - 两次 fork、中间那个在主程序查到它之前就退了：它的孩子认不出来，收不到。
  - 你的进程（或你的一个子进程）在主程序看见之前 exec 了、又 fork、又马上退出：这样起的、又在父亲退出以后 exec 的孩子认不出来。
  - 追踪表满了（活着的 4096 个、脱离出去的 256 个）、补扫超了每秒 50 次以后起的。
  - 主程序被强杀时，几毫秒前刚脱离出去、还没登记给看门进程的。
  - 写了 `detached = "keep"` 的，有意不收。
- **画布的共享内存**：主程序建段时先起一个随机名字、马上删掉名字。主程序正好在这两步之间被强杀，会留下一个名字（几微秒的空当），重启电脑前一直占着那段内存。
- **Dock 上的「退出」**：经系统的退出事件走，不经窗口的关闭请求，不弹确认（菜单里的「退出」、⌘Q 会询问）。

## Rust 小库

完整的例子是内置的示例插件：程序 `crates/finyard-plugins/src/bin/example.rs`，清单在 `plugins/example/`。输入框、按钮、通知条、200 行的列表、动静条、定时做事都有，注释写了每一段为什么这样写。它的界面是声明式的，第三方插件可以直接照抄；只有几十行的最小声明式例子是 `crates/finyard-plugin/examples/decl.rs`。

使用 `finyard-plugin` 编写最小插件的入口结构（参考 `crates/finyard-plugin/examples/decl.rs` 与 `crates/finyard-plugin/examples/minimal.rs`）：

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
- 3 号的通道（上面「递描述符的通道」）小库自己认、自己收：收到的消息和标准输入来的一起按到达先后交给处理函数；
  处理函数里用 `cx.take_fd()` 拿走这一条带来的描述符（只能拿一次），没拿走的这一条处理完就关。排着没处理的描述符最多 16 个，多了的当场丢掉、关掉。
- 输入结束或收到 `bye`：主循环取下一条之前就看到，不再处理排着的消息，排着的描述符都关掉，`run` 返回。
- 要主程序收掉某个子进程的后代（`host.procs` 的 `reap`）：起它时马上用 `finyard_plugin::proc_uid(child.id())` 记下它的唯一编号（查不到是 `None`）。
- 起子进程：用了画布、转交连接的，在 `pre_exec` 里调 `finyard_plugin::close_leaked_fds`（不分配内存；列不全返回错误，子进程不 exec）：

```rust
use std::os::unix::process::CommandExt;
let mut c = std::process::Command::new("/bin/sh");
unsafe { c.pre_exec(finyard_plugin::close_leaked_fds) };
```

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

### 插件给插件、选择框、分区号

用别的插件：`cx.call_to(to, cap, method, args)`（等，默认 10 秒）、`cx.call_to_then(…, |状态, 把手, 结果| …)`（不等，有界面的插件用这个）、`cx.sub(to, cap, method, args)`（等到接通，返回订阅的号；等超时了小库自己发 `unsub`，和 `cx.unsub` 一样，已经收进来还没交的事件、断开都丢掉）、`cx.sub_then(to, cap, method, args, |状态, 把手, 结果| …)`（不等的订阅，接通了或到点了主循环调它，结果是订阅的号）、`cx.unsub(号)`（之后不再收到这个订阅的事件、也不调 `on_unsub`，已经收进来还没交的也丢掉）；`.on_sub_event(|状态, 把手, 号, 名字, 数据| …)`、`.on_unsub(|状态, 把手, 号, 原因| …)`、`.on_peer(|状态, 把手, peer| …)`。

要转交连接：`cx.call_to_conn(to, cap, method, args)`（等，默认 10 秒，返回 `(回包, OwnedFd)`）、`cx.call_to_conn_then(…, |状态, 把手, 结果| …)`（不等）；别的线程用 `Sender` 上的 `call_to_conn`、`call_to_conn_timeout`。回了 `ok` 却没带连接是 `Error::NoConn`。超时以后才到的连接小库关掉。提供方的 `Req` 多了 `from_gen`、`conn` 两个字段，`conn` 为真时在处理函数里用 `cx.take_fd()` 拿连接。
小库收进来、还没处理的订阅事件最多 1024 条、8 MiB，超了断那个订阅、调 `on_unsub`，原因 `slow`；全部攒着的消息到 4096 条或 32 MiB，读线程停下不读。

提供能力：`.serve(cap, |状态, 把手, req| Serve::Now(结果) 或 Serve::Later)`；之后任何线程用 `sender.served(号, 结果)`、`sender.emit(号, 名字, 数据)`、`sender.end_sub(号, 原因)`。名字不合规则、内容超 192 KiB 当场返回错误；一个号只回第一次。

列表往后加：`cx.list_append(view, name, rows)`。

文件夹选择框：`cx.pick_folder(view, 标题, Some(从哪开始), |状态, 把手, 结果| …)`。不等：发出去就返回 `req`，有回答了主循环调它。结果是 `Ok(路径)`，或者 `Err(原因)`：`cancel`、`busy`、`view_closed`、`invalid`。
选文件：`cx.pick_file(…)`，参数、结果和 `pick_folder` 一样。

视图在哪一块分区：`cx.pane_of(view)`，`Some("布局号-分区号")`；视图没开、老的主程序没带是 `None`。

### 画布、关之前问一声、不等的发送

- `finyard_plugin::surface::Surface`：一块画布的往来。`.on_canvas_geom(|状态, 把手, 视图, 名字, 宽, 高, 缩放| …)` 里 `surface.want(cx, 宽, 高, 条高)` 要段；
  `.on_canvas_buf(|状态, 把手, 回答| …)` 里 `surface.on_buf(回答)`（成功的段小库已经映射好，`surface.mem` 里 `row_mut(条号)` 写像素）；
  `surface.frame(cx, 条号, set)` 发一帧；`.on_canvas_ack(|状态, 把手, ack| …)` 里 `surface.on_ack(&ack)`；
  定时（`every`）调 `surface.tick(cx)`：要段 2 秒没回音再要、一帧 1 秒没结局扔掉这一段要新的（之后 `surface.full_redraw` 是 true，要整屏重画）。`surface.can_draw()` 为真才写、才发。
- `.on_close_check(|状态, 把手, 视图| Guard { text, state, unknown })`：注册了 `hello` 就带 `close_check`。
- `sender.try_send(消息)`：发出队列满了当场返回 `Error::Full`，不等。`Surface` 发 `canvas_size`、`canvas_frame` 都用它。
- `sender.clip(视图, 凭条号, 字)`：写剪贴板。
- `.on_exit(|状态, 把手| …)`：要结束了（收到 `bye`、标准输入读到结尾都算），`run` 返回之前调一次。收尾要快：主程序给 `bye` 1 秒。
