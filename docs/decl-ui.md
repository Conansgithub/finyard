# 声明式界面

插件用 JSON 说「要显示什么」，主程序用自己编好的元件画。插件不带界面文件，写的代码也不进主程序。

- **谁都能用**：随程序发的插件、放在 `<FINYARD_HOME>/plugins/` 里的插件走完全同一条声明式路径。
- 主程序已全面切换为 GPUI 0.3.0 + GPUI Kit 1.2.0 原生渲染与固定两栏桌面工作台，不再支持外部界面模板文件（清单 `[ui]` 写 `file` 会被拒绝，见 [protocol.md](protocol.md)）。
- 自带的插件里有界面的 7 个全都用它：插件管理、示例插件、终端、SSH、待处理、工作区（同进程承载侧栏树与「代理管理」双视图）、对话。照着抄看示例插件 `crates/finyard-plugins/src/bin/example.rs`；消息流看对话插件 `crates/finyard-chat/src/ui.rs`。
- 固定工作台壳层通过 `view_open.context` 与保留回调 `_host_context` 向视图下发模式和上下文（如侧栏 `mode: "sidebar"`、代理管理 `mode: "agents"`、对话 `mode: "workbench"`、终端 `cwd`），内置声明式插件通过 `navigate` 消息与主壳联动。

## 清单

```toml
[ui]
mode = "declarative"
min_width = 360
min_height = 260
```

`mode = "declarative"` 和 `file` 不能同时写。分区比 `min_width`、`min_height` 小时，主程序提示拉大一点，不画。

## 怎么发、怎么收

走的还是那条一行一个 JSON 的管道。收到 `view_open` 以后发整棵树：

```json
{"t":"ui","view":7,"root":{"type":"page","children":[
  {"type":"text","text":"要跑 cargo test"},
  {"type":"input","key":"note","placeholder":"补一句话"},
  {"type":"toolbar","children":[
    {"type":"button","text":"允许","tone":"call","action":{"name":"answer","args":["n1",0,{"input":"note"}]}}]}]}}
```

发完第一棵，照旧回一条 `view_ready`。东西变了就再发一整棵，主程序自己和上一棵比，只动变了的地方。没变就别发。

点了、改了、按了回车，主程序发的是现有的 `cb`，格式没变：

```json
{"t":"cb","view":7,"name":"answer","args":["n1",0,"只改这一处"]}
```

Rust 小库里是 `cx.ui(view, 树)` 和 `App::on("answer", …)`，`view_ready` 小库自己回。能直接编的最小例子：`crates/finyard-plugin/examples/decl.rs`；完整一点的是示例插件。

### 事件

`{"name": "…", "args": […]}`

- `name`：小写字母、数字、`.`、`-`、`_`，1 到 64 字节。
- `args`：最多 8 个，每个是数、真假、`null`、字符串（最多 4 KiB），或者 `{"input": "输入框的 key"}`（规矩和 `key` 一样：不能是空的，不能有控制字符）。后一种在发出去的那一刻换成那个输入框里的字。
- 参数还有两种写法：
  - `{"take": "输入框的 key"}`：同 `input`，交出去的同时把那个输入框清空。「发送」用它：清空的正好是交出去的那些字，插件回话之前接着打的字不会被冲掉。没交出去（插件没响应、超过 256 KiB）就不清。
  - `{"clip": true}`：换成一张写剪贴板的凭条号，插件拿它回 `clip`（见 [protocol.md](protocol.md) 的「复制、粘贴」）。凭条 2 秒内用一次，这个分区要正选中着。「复制整条」用它，全文不用放进树里。
- 不合规则：那个控件画成点不了的，回一条 `warn`。

## key

`key` 是一个节点的名字，一棵树里不能重复。主程序靠它认出「还是原来那一个」。

- 列表里的行、卡片都写上 `key`：中间插一行、调个顺序，别的行不会重画，焦点也不丢。
- **`input` 必须写 `key`**。不写也画得出来，但前面的节点一变，打了一半的字就丢了，主程序会回 `warn`。
- **`canvas` 必须写 `key`**，规矩也更严，见「画布」。不合规矩的整块不画。
- 没写的按「上一层/类型和第几个」编一个。1 到 1024 字节，不能有控制字符。

## 主程序替插件管着的

插件不用管，也改不了：

| | 怎么算 |
|---|---|
| 打的字、光标 | 归主程序。插件发新的树，写了什么 `value` 都不动它。只有 `seq` 换了一个数，才换成 `value` |
| 滚到哪 | 归主程序。`list` 的 `seq` 换了一个数才回到最上面，`feed` 的换了才到最下面 |
| 焦点 | `"focus": true` 只在输入框、画布刚出来，或者输入框的 `seq` 变了时给一次，而且要这个分区正选中着、没有弹着确认框。确认框答完，焦点回到原来的输入框、画布 |
| 画布上的画面 | 归主程序。画布暂时不在树里（换成一张菜单），画面还留着，放回来马上就有 |

输入框、列表暂时不在树里（翻到别的页），打的字、滚到的地方还留着，最多留最近的 32 份。视图关了就都没了。

不在树里的输入框，留着的字照样取得到：同一个视图里，事件写 `{"input": "它的 key"}` 就是上次打的字。所以分几页填的表，最后一页的「保存」能把前几页的字一起带走。从来没出现过的 key、已经丢掉的，取到的是空字符串。

## 节点

每个节点都有 `type`，都可以写 `key` 和 `label`（读屏念的名字，不写就念上面的字）。颜色、字号、间距跟着主题走，插件不能写。

### 放别的东西的

| `type` | 是什么 | 里面能放 |
|---|---|---|
| `page` | 最外面那一层，只能有一个。`"flush": true`：四周不留白，整块都是画布时用 | 除了 `spacer` 和它自己，都能放 |
| `split` | 左右两栏：`left`、`right` 各是一个数组。右栏有底色，`label` 是右栏的名字 | 除了 `spacer`、`page`、`split` |
| `header` | 一页的标题：`text`、`badge`（旁边的墨块，空的不画），`children` 靠右 | `button`、`input`、`text`、`bars`、`spacer` |
| `toolbar` | 横着的一排 | 同上 |
| `list` | 能滚的列表。`empty`：空着时的一句话。`rows`：最多露几行，不写就占满剩下的高度。`more`：滚到底时发的事件，用来接着拿后面的 | 「单个的」那张表里除了 `spacer`、`bars`、`canvas`、`log`、`feed` 的，加上 `toolbar`、`card`、`section` |
| `card` | 一张卡：`text`、`since` 在带颜色的头上，`tone` 不写是 `call`；`value`：读屏念的值，不画出来 | 「单个的」那张表里除了 `spacer`、`bars`、`canvas`、`log`、`feed` 的，加上 `toolbar` |
| `section` | 往里缩一截的一段，跟在一行下面放展开的内容 | 同上 |

### 单个的

| `type` | 属性 |
|---|---|
| `text` | `text`；`style`：`body`、`small`、`read`、`strong`、`title`、`code`（等宽）；`shade`：`normal`、`dim`、`faint`；`bold`；`lines`：正好几行，不写就要几行给几行（在 `header`、`toolbar` 里不写是 1 行）；`max_lines`：最多几行，一栏里放不下时先压它，最少留 1 行（和 `lines` 只写一个）；`action`：写了就能点；`edit`：`{"label": …, "action": …}`，点了原地变成输入框，回车把新的字加在 `action` 的参数最后发出去，焦点走了就算了（改名用） |
| `kv` | 一行「名字、值」：`text`、`value` |
| `group` | 列表里的组名：`text`、`count`、`tone` |
| `row` | 列表的一行：`text`、`note`（跟在后面的小字）、`sub`（第二行）、`hl`（第二行前面要人注意的字，`"hl_end": true` 放到后面）、`since`（靠右的时间）、`bars`（右边的动静条）、`status`、`selected`、`action`；右边放一样：`button`：`{"text": …, "action": …}`，或者 `switch`：`{"on": …, "enabled": …, "action": …}` |
| `choice` | 几个里挑一个的一行：`text`、`note`（跟在后面的说明）、`selected`、`action` |
| `input` | 输入框：`key`、`placeholder`、`value`、`seq`、`focus`、`enabled`、`change`（每改一下发一次）、`submit`（按回车发）；`multiline`、`offer` 见「多行输入框」 |
| `button` | `text`、`tone`、`enabled`、`action` |
| `banner` | 要人看到的一行：`text`、`tone` |
| `log` | 一段日志，占满剩下的高度，自己能滚，停在最下面时跟着新的行走：`lines`：`[{"time": …, "text": …}]`，`first`：第一行是第几行。只能放在 `page` 和 `split` 的两栏里 |
| `canvas` | 插件自己画像素的一块，占满剩下的高度，见「画布」。只能放在 `page` 和 `split` 的两栏里 |
| `feed` | 一段消息流，占满剩下的高度，见「消息流」。只能放在 `page` 和 `split` 的两栏里 |
| `bars` | 动静条：`bars` 是 0 到 3 的数，最多 20 格，多的只画最后 20 格。只能放在 `header`、`toolbar` 里 |
| `divider` | 一条横线 |
| `spacer` | 把后面的推到右边，只能放在 `header`、`toolbar` 里 |

- `tone`：`plain`、`primary`（只给按钮，主要的那个）、`call`（等人回应）、`alert`（出了问题、危险）。
- `status`：`run`、`start`、`stopped`、`done`、`ask`、`hang`、`error`、`unusable`。不写就不画记号。
- `switch` 画的一直是树里写的那个样子：点了只发事件，插件换了树它才动。所以插件还在想的时候，开关不会先翻过去又翻回来。
- `log` 的 `first`：日志只留最后一段时，掉了几行就加几，主程序只动头尾，人滚到一半的地方不跳。

## 多行输入框

`input` 写 `"multiline": true`：字多了往下长，最多露 8 行，再多在里面滚。

- 回车发 `submit`，Shift+回车换行。输入法还在拼的时候按回车只管上屏，不发。
- 最多 2 万个字、80 000 字节。再打、再贴的不收，框下面写「太长了」。插件自己放进来的超了 80 000 字节截断，超了 2 万个字整段不收，框里还是原来的字。
- `"focus": true` 的多行输入框还管两件事：视图自己拿到焦点时转给它；人在消息流里选着字时接着打字，字进它里面。
- `offer`：`{"seq": 3, "text": "…", "action": …}`，请主程序放一句进来（没发出去的话还给人）。一个 `seq` 只看一次：框空着就放进去、发 `action`；人正写着就不动，也不发。

## 消息流

对话这类「一条一条往下长」的内容用它。行不在树里：树里只有一个 `feed` 节点，行走 `list` 消息，来一个字只动最后一行，也不占 500 个节点。

```json
{"t":"ui","view":7,"root":{"type":"page","children":[
  {"type":"feed","key":"chat","label":"对话","empty":"还没有消息","seq":0},
  {"type":"toolbar","children":[
    {"type":"input","key":"say","multiline":true,"focus":true,"submit":{"name":"send","args":[{"take":"say"}]}}]}]}}
{"t":"list","view":7,"name":"chat","reset":[{"type":"user","key":"n1","badge":"你","text":"看一下测试"}]}
{"t":"list","view":7,"name":"chat","append":[{"type":"reply","key":"n2","badge":"C","children":[{"type":"text","style":"read","text":"在看"}]}]}
{"t":"list","view":7,"name":"chat","row":1,"value":{"type":"reply","key":"n2","badge":"C","children":[{"type":"text","style":"read","text":"在看，都过了"}]}}
```

- `feed` 必须写 `key`，`list` 的 `name` 写它；一棵树一段。先发带 `feed` 的树，再发行：树里没有这段消息流时，它的 `list` 不收，回 `warn`（`type`）。
- 三种 `list` 的意思见 [protocol.md](protocol.md) 的「属性、列表、回调」：`reset` 换整张，`row` 改一行，`append` 往后加。`feed` 还在树里，行就还在；从树里拿掉，行跟着没了，再放回来要重新 `reset`。
- **滚动**：停在最下面时跟着新的走；人往上翻过，新的进来、哪一行变长都不拉回去；自己滚回最下面又跟着。前面加了行（翻更早的消息），正看着的那几行留在原处。`seq` 换了一个数到最下面。

一行是下面几种之一，都写上 `key`（一段里不重复）：

| `type` | 是什么 |
|---|---|
| `user` | 人说的话：`text`、`badge`（前面的小墨块）、`since`（靠右的时间） |
| `reply` | 回答：`badge`，`children` 里只放 `text`，都能拖着选、能 ⌘C。别处的 `text` 写 `"style": "code"` 的也能 |
| `fold` | 点开才看得到的一段（思考、工具）：`text`、`open`、`action`，`children` 里只放 `text`，`open` 时才画。点了只发事件，开不开由插件换这一行 |
| `card`、`toolbar`、`text`、`banner` | 和树里的一样。卡片里能放 `input`：别的行怎么变，打了一半的字、焦点都在 |

行里的事件和树里的一样写。批准这类要紧的按钮，把批的是哪一条写死在参数里（`{"name":"permit","args":[12,true]}`），别靠「现在最后一张卡」去猜。

## 画布

终端这类一格一格自己画的，在树里放一个 `canvas`，像素经共享内存交给主程序，不走 JSON，中间不多拷。别的东西（按钮、菜单、状态）照样用上面那些节点。

```json
{"type":"page","flush":true,"children":[
  {"type":"toolbar","children":[{"type":"button","text":"本机 ▾","action":{"name":"bar"}}]},
  {"type":"canvas","key":"screen","label":"终端","focus":true}]}
```

- `key` 就是这块画布的名字：`canvas_geom`、`canvas_size`、`canvas_frame` 里的 `name` 写它。小写字母、数字、`.`、`-`，1 到 64 字节，一棵树里不重复。
- 怎么要共享内存、怎么出帧、上限多少，见 [protocol.md](protocol.md) 的「像素画布」。每一帧的 `set` 里能写四样：`cursor-x`、`cursor-y`、`cursor-h`（光标在哪、多高，输入法跟着它），`motion`（没按着键也要鼠标移动）。写了别的，整帧不要。
- `view_ready` 之后，树里的每块画布都出过一帧，这个视图才算好。
- 不在树里的画布：不等它，人也碰不到它。画面替它留着，插件接着出的帧照样收。树里树外一共最多留 4 块，再多就丢最早离开的。

画布上的键盘、鼠标直接发给插件，不用写 `action`。最后一个参数都是画布的 `key`：

| `name` | `args`（坐标是物理像素） |
|---|---|
| `key` | 键名, ctrl, alt, shift, meta, 画布 |
| `text` | 打的字、输入法上屏的字, 画布 |
| `mouse` | `down`、`up`、`move`, 键（0 左、1 中、2 右、3 别的键）, x, y, shift, ctrl, alt, 画布 |
| `wheel` | dx, dy, x, y, shift, ctrl, alt, 画布 |
| `focus` | 有没有焦点, 画布 |
| `copy` | 凭条号, 画布 |
| `paste` | 剪贴板里的字, 画布 |

键名、修饰键、复制和粘贴的规矩见 [protocol.md](protocol.md) 的「像素画布」。

## 上限

每一条都由主程序查，插件发什么都不会让主程序崩。

| | 上限 | 超了怎么办 |
|---|---|---|
| 层数 | 6，`page` 算第 1 层 | 那一块换成一行「（嵌得太深，没有显示）」 |
| 画布 | 4 块 | 多的那几块换成一行占位的字 |
| 日志 | 200 行（一段只算 1 个节点）；每行的 `time`、`text` 各 1024 字节 | 只画最后 200 行；字截断，末尾加「…」 |
| 节点 | 500 个，消息流的行不算 | 从最长的那几张列表截起，末尾写「（还有 N 项，放不下了）」。小的那些（按钮、标题）还在 |
| 消息流 | 整段 2000 个节点（行和行里的都算）、1000 KiB；这个视图连树一共 4 MiB | 那一条 `list` 不收，回 `warn`（`range`），画着的不动 |
| 一段字 | 16 KiB：`text`、`banner` 的 `text`，`list`、`feed` 的 `empty`，单行 `input` 的 `value`；消息流的行里 256 KiB | 截断，末尾加「…」 |
| 多行输入框 | 80 000 字节、2 万个字 | 见「多行输入框」 |
| 一行字 | 1024 字节：其余的字 | 截断，末尾加「…」。换行和别的控制字符换成空格 |
| 一棵树 | 1000 KiB | 整棵不收，画着的那棵不动 |
| 发给插件的一个事件 | 256 KiB | 不发，回 `warn`（`range`，`name` 是事件名） |

样子不对的：

- 不认识的 `type`：换成一行「（这一版画不出「x」）」，别的照画。新的插件放到老的主程序里也能用。
- 不认识的属性：不管它。属性的值不认识、类型不对：按默认的画。
- `log` 的 `lines` 里不是对象的：画成一个空行，不回 `warn`。
- 放错了地方：换成一行「（「x」不能放在这里）」。
- 最外面不是 `page`：整棵不收，画着的那棵不动。

有问题就回 `warn`（`type` 是样子不对，`range` 是超了上限），`name` 是出问题的那个节点的 `key`。一棵树最多报 8 处，同一个名字每分钟最多一次。原因写在主程序的日志里。

插件没响应的时候，点了什么都不攒着，缓过来以后不会补发。
