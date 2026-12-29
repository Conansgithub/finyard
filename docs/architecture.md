# finyard 架构设计

本文档概述 finyard 的三层架构、工作区模块划分、插件进程隔离与守护机制、插件间能力依赖模型以及设计边界。

---

## 1. 分层与设计原则

finyard 由三层底座与插件生态组成：

1. **核心层（`finyard-core`）**：负责插件发现与热监听、清单校验、进程启停与守护、协议消息路由与配额控制、单实例锁、设置存储、三通道协调防自批及插件间能力转发。核心层**零 GUI 依赖**，由编译器边界强制隔离。
2. **纯逻辑壳层（`finyard-shell`）**：负责固定两栏工作台状态机（`workbench.rs`：固定逻辑槽位、`layout.json` v2 持久化与旧版 v1 静默平滑迁移、按工作区 `wt_id` 隔离的多标签终端组、跨槽位上下文路由）、55 项主题令牌映射、关闭前确认事务、通知条队列、声明式界面状态机（离树草稿、消息流、画布光标）、共享内存画布拷贝与限速以及外部控制协议解析。同样**零 GUI 依赖**，支持毫秒级纯单元测试。
3. **桌面界面层（`finyard-app`）**：基于 **GPUI 0.3.0 + GPUI Kit 1.2.0**（macOS Metal 原生加速）实现固定两栏桌面工作台（固定可折叠左侧边栏 + 精简顶栏 + 无铬主舞台 + 底抽屉/右分屏多标签终端 + 设置页收拢旧插件管理与示例调试）、明/暗主题联动、全部 25 种声明式原语、Markdown 语法高亮与虚拟化消息流、共享内存像素画布（`ShmCanvasElement` 与隐藏标签纹理即时释放）、中文输入法适配、模态确认框/Toast 通知条及原生文件/目录选择框。
4. **插件层（`plugins/` 与用户插件目录）**：所有具体业务（插件管理、主题、ACP 代理接入、对话界面、工作区树与代理管理、待处理、终端、SSH 等）均为独立插件，内置共 **8 个进程插件 + 2 套纯数据主题**。

核心层、纯逻辑壳层与界面层之间仅通过明确的事件、命令（`ShellCommand`）与渲染边界（`ShellSink`）交互：核心向壳层推送带代次（generation）的状态与已解析 JSON 消息，界面层向壳层提交用户交互并执行平台副作用。

---

## 2. 工作区与目录布局

### 代码包（Workspace Crates）

| Crate | 产物 | 职责 |
|---|---|---|
| `crates/finyard-plugin` | 库 | 插件协议 v1 消息类型、配额常量（`proto`）、`agent` 能力契约类型（`agent`）、描述符通道（`chan`）、像素画布客户端（`surface`）及 Rust 插件开发 SDK（`sdk`） |
| `crates/finyard-core` | 库 + `finyard-watcher` | 核心宿主逻辑与独立看门进程（后代追踪、描述符转交，零 GUI 依赖）；核心能力 `host.plugins`、`host.procs`、`host.worktree`、`host.needs`、`host.coord` |
| `crates/finyard-shell` | 库 | 零 GUI 依赖的纯逻辑壳层（固定工作台状态机 `workbench.rs`、`layout.json` v2 及 v1 平滑迁移、按工作区多标签终端组、主题、关闭守护、通知队列、声明式状态机、共享内存画布状态机、控制协议解析与格式化） |
| `crates/finyard-app` | 库 + `finyard` | 基于 GPUI 0.3.0 + GPUI Kit 1.2.0 的固定两栏工作台主程序：无铬主舞台、25 种声明式原语与虚拟化消息流、共享内存像素画布（BGRA8 1:1 HiDPI 与隐藏标签纹理零泄漏释放）、虚拟屏零抢焦点启动支持及 `#[gpui_kit::test]` 自动化交互测试套件 |
| `crates/finyard-plugins` | `manager` / `example` / `testkit` | 内置插件管理（收拢至「设置 → 插件管理」）、示例插件（收拢至「设置 → 示例与调试」）以及集成测试辅助插件 |
| `crates/finyard-acp` | 库 + `finyard-acp` | 零一等公民的统一外部代理提供方插件（无界面，`provides = ["agent"]`）：通过本机 `PATH` 自动探测、官方 ACP 注册表与本地 `agents.json` 三源平等接入全部外部 ACP 代理并支持热重载，无隐式默认代理；纯 Rust `freehand` 仅作为末尾普通可选兜底（`builtin_fallback`），一个会话一个代理进程，按空闲时长回收与唤醒，并接 `host.coord` 收交办、报事实 |
| `crates/finyard-freehand` | 库 | 极简编程智能体的核心：一个循环、一个 `bash` 工具、模型能改的上下文，直连模型的 API；由 `finyard-acp` 接成末尾可选兜底 `freehand` |
| `crates/finyard-chat` | 库 + `finyard-chat` | 对话界面插件（`uses = ["agent", "host.worktree", "host.needs", "host.coord"]`，0 `provides`）：主对话流内联审批 4 类待处理卡与 6 工具协作进展卡、全局空闲回收热同步、显式默认代理空态引导 |
| `crates/finyard-workspaces` | 库 + `finyard-workspaces` | 工作区树与代理管理插件（`uses = ["agent", "host.worktree"]`，0 `provides`，不新增第 9 个进程）：左侧 264px 紧凑折叠树（`仓库 → 工作区 → 会话` 5 态圆点，建/看/清理 git 工作区）与左下角「代理管理」完整面板（消费 `agent` v1.2 四项热重载管理方法） |
| `crates/finyard-needs` | 库 + `finyard-needs` / `finyard-mcp` | 待处理插件（`uses = ["host.needs", "host.coord"]`）：全局「待你拍板」总队列、回答与操作记录查询；`finyard-mcp` 是挂给外部代理的协调工具桥（严格锁定 6 个工具，连回核心的代理通道） |
| `crates/finyard-term` | 库 + `finyard-term` | 同目录人机隔离终端插件（`uses = ["ssh.shell"]`，0 `provides`，严禁声明 `agent`/`host.coord`/`host.needs`，清单声明 `detached = "keep"`），经 `ViewOpen.context.cwd` 单向绑定工作区目录并通过共享内存像素画布逐行渲染 |
| `crates/finyard-ssh` | 库 + `finyard-ssh` | SSH 主机管理与连接插件（`provides = ["ssh.shell"]`），支持跳板链、钥匙串存储与 `~/.ssh/config` 导入 |
| `crates/finyard-fake-acp` | 库 + `fake-acp` | 讲 ACP（Agent Client Protocol）的模拟外部代理与测试用客户端，仅用于离线测试 |
| `tools/finyard-probe` | `finyard-probe` | 外部进程级测试探针（用于虚拟屏零抢焦点真窗口验收、画布纹理与内存/时延观测，不随主程序发行） |

### 运行期数据目录

默认根目录为 `~/Library/Application Support/finyard/`（可通过环境变量 `FINYARD_HOME` 覆盖）：

| 数据项 | 路径 | 说明 |
|---|---|---|
| 内置插件 | `<可执行文件目录>/plugins/`（打包 `.app` 时位于 `Contents/Resources/plugins/`） | 只读，启动时扫描一次 |
| 用户插件 | `<FINYARD_HOME>/plugins/` | 启动时注册 macOS FSEvents 监听并首次扫描，后续按防抖合并（300 ms 静默 / 1 s 上限）增量重扫 |
| 持久化设置 | `<FINYARD_HOME>/settings.json` | 当前主题 ID 与各插件启用/权限同意记录（单文件上限 1 MiB） |
| 工作台布局 | `<FINYARD_HOME>/layout.json` | 固定工作台 v2 布局（窗口尺寸、侧边栏宽度/折叠态、终端停靠模式与比例、当前主视图、空闲回收预设；自动静默迁移旧版 v1 分屏配置，单文件上限 1 MiB） |
| 协调事件流 | `<FINYARD_HOME>/coord/events/<UTC 日期>.jsonl` | 交办、待处理、会话轮次的唯一事实来源，按天分片、只往后加（目录 `0700`、文件 `0600`） |
| 代理通道套接字 | `<FINYARD_HOME>/coord/agent.sock` | 协调工具桥连回核心用，只有本人能连；路径超过系统上限时改放系统临时目录 |
| 插件私有数据 | `<FINYARD_HOME>/data/<plugin_id>/` | 通过 `FINYARD_DATA_DIR` 注入各插件 |
| 运行日志 | `<FINYARD_HOME>/logs/{host,watcher}.log`、`logs/plugins/<id>.log` | 按大小轮转（主日志 4 MiB、看门/插件日志 1 MiB，各保留 1 份旧档） |
| 单实例锁 | `<FINYARD_HOME>/finyard.lock` | 启动即加 `flock(LOCK_EX | LOCK_NB)`，同一数据目录只允许一个主程序实例 |

所有配置写入采用「先写临时文件再原子改名」策略；若配置文件损坏或超限，主程序会将其改名留底为 `<name>.bad-<timestamp>` 并回退默认值，同时通过通知条提示用户。

---

## 3. 插件形态与生命周期

### 三种插件形态

一个插件即一个文件夹，根目录包含清单 `plugin.toml`（普通文件，上限 64 KiB）：

| 类型 | 清单声明 | 独立进程 | 典型示例 |
|---|---|---|---|
| **带进程带界面** | `[process]` + `[ui]`（`mode = "declarative"`） | 有 | 插件管理、示例插件、终端、SSH、工作区、待处理、对话插件（全部采用声明式 JSON） |
| **纯进程能力方** | `[process]` | 有 | 统一外部代理插件（`finyard.acp`） |
| **纯数据插件** | `[theme]` | 无 | 浅色/深色主题 |

- 仅内置且声明 `uses = ["host.plugins"]` 的插件为**固定插件**（当前即插件管理），禁止停用或在正常运行时被重启，确保用户始终保有管理入口。
- 用户目录里的插件清单声明了旧式 `[ui]` 界面文件（`file`）的，标 `manifest_error` 并提示改用声明式界面，不起进程（见第 6 节）。
- 新放入用户目录的插件默认处于 `discovered`（已发现）状态，须由用户在确认框中显式点击启用后才运行；若其清单后续新增 `uses` 能力，重新启用前须再次确认。

### 状态与故障恢复

- **代次（Generation）隔离**：插件每次启动分配严格递增的代次号。所有消息、回调、定时器与退出事件均附带代次，界面与核心在应用前核对代次，自动丢弃旧代次残留事件。
- **卡顿检测**：核心每秒向运行中的插件发送 `ping`，若最早未回复的 `ping` 超过 3 秒未收到匹配 `pong`，将其标记为 `unresponsive`（没响应）并在分区显示提示遮罩与重启按钮，但不自动强杀，也不阻塞界面线程。
- **自动重启与熔断**：插件意外退出后自动重启（滚动 60 秒内第 1 次延迟 0.2 s、第 2 次 0.5 s，总恢复截止 3 秒）；60 秒内第 3 次崩溃则停止自动重启并转入 `error` 状态，等待用户排查或手动重启。

---

## 4. 进程隔离、启动闸门与看门进程

### 启动闸门（Gate）与看门进程（`finyard-watcher`）

为防止主程序异常崩溃或被强杀后留下孤儿插件进程，finyard 采用独立看门进程 + 启动闸门设计：

1. 主程序获取单实例锁后启动 `finyard-watcher --watch`（独立进程组），看门进程就绪后回报 `ready`。
2. 每次启动插件时，主程序先启动 `finyard-watcher --gate <插件可执行文件>`（独立进程组，仅继承 0/1/2 号描述符，关闭 3 号以上全部泄漏描述符）。
3. 主程序读取闸门进程 PID 与启动时间（`proc_pidinfo`），向看门进程登记并等待确认（250 ms 超时）。登记成功前，插件自身代码一行不会执行。
4. 确认后主程序写入 `go\n`，闸门进程 `exec` 原地替换为插件二进制（PID 与启动时间不变）。
5. 主程序正常退出或用户停用插件时：发 `bye`（等 1 s）→ 发 `SIGTERM`（等 1 s）→ 执行「先冻后杀」→ 先向看门进程注销登记，再回收根进程。
6. 若主程序崩溃（发行版配置 `panic = "abort"`）或被 `SIGKILL`，内核关闭主程序管道写端，看门进程读到 EOF 后对所有已登记进程执行「先冻后杀」并写 `logs/watcher.log`。

### 「先冻后杀」回收算法

主程序与看门进程共用同一套 `reap` 实现：
1. 核对根进程启动时间（防 PID 复用误杀），校验通过后先对根与进程组发 `SIGSTOP` 冻结，防止继续 `fork`。
2. 循环扫描已核对进程组成员及已冻结进程的直接子进程，逐一核对归属与启动时间并冻结，直至扫描稳定或到达共享 500 ms 截止时间。
3. 核对身份后逐个并整组发送 `SIGKILL`。

### 已知进程回收边界

以下操作系统层面的边界无法由用户态宿主完全兜底，插件作者应遵守协议约定（读到 stdin EOF 即退出）：
- 插件子进程调用 `setsid` 脱离进程组且其父进程先退出后被 `launchd` 收养；
- 看门进程与主程序在同一瞬间被同时强杀（如 `pkill -f finyard`）；
- 子进程提权切换用户（`EPERM`）或由系统服务（如 `open -a` / `launchd`）间接拉起。

---

## 5. 插件间能力依赖（单层规则）

核心支持插件向其他插件提供能力（例如 `finyard.acp` 提供 `agent`，`finyard.chat`、`finyard.workspaces` 消费 `agent`），采用**严格单层依赖**：

- **规则**：凡 `provides` 非空的插件，其 `uses` 中不得包含其他插件提供的能力（只允许使用底座能力）。
- **双重校验**：读取 `plugin.toml` 时静态校验；运行期每次转发 `call`/`sub` 时按该代次启动时锁定的清单快照二次校验。
- **不经过界面线程的低延迟路由**：插件间的 `call`（带 `to`）、`sub`、`unsub`、`served`、`emit` 由读线程直接分流至插件表线程转发，绕开界面线程轮询周期。
- **背压与隔离**：转发通道设有独立内容上限（192 KiB/条）与发出队列水位保护，避免一个慢消费或洪泛插件拖垮另一个插件或主程序。
- **需要跨插件协调的能力放在核心**：待处理（`host.needs`）与代理间协调（`host.coord`）若做成中转插件会同时「提供能力」又「使用 `agent`」，违反单层规则；因此事件流、状态与认人在核心（`crates/finyard-core/src/coord/`），界面与工作流仍在插件。人通道、插件通道、代理通道分开认人，代理没有任何回答待处理的入口（见 `docs/protocol.md`）。

### 一件交办怎么走

```
代理 A ──assign──▶ finyard-mcp ──代理通道（令牌）──▶ 核心：写事件流，状态 sent
                                                      │ deliver（host.coord）
                                                      ▼
                            finyard.acp：开一次性会话 B，压着这句话 ──delivered──▶ 核心：令牌生效，状态 working
                                                      │ 说给代理
                                                      ▼
代理 B ──report_progress──▶ 核心：只记一笔，不叫醒 A
代理 B ──report_result───▶ 核心：状态 returned ──deliver（下文）──▶ finyard.acp ──▶ A 开新一轮
B 这一轮结束 ──▶ finyard.acp 停掉 B 的进程，收光它的后代（自己按快照收一遍，再请核心 `host.procs` 收一遍）
```

代理要权限走 `need_open` 进待处理，人在待处理插件里点了，核心经 `deliver`（`permit`）送回去；代次、轮次对不上的不交给代理。没有下文、送不到、超时、轮数用完、代理退了，都变成待处理里的一件异常，由人定。

---

## 6. 界面渲染与安全边界

- **统一声明式 JSON 协议**：全部 7 个有界面的内置插件与所有第三方插件走同一条声明式路径——清单写 `[ui]` 与 `mode = "declarative"`，插件仅发送结构化 JSON 树、增量消息流（`feed`）或共享内存像素画布（`canvas`），由 GPUI + GPUI Kit 编译期原生组件渲染。主程序不再内置界面解释器，插件代码不进入主程序进程。
- **严格配额与降级保护**：层级深度（6 层）、节点数（500）、消息流节点数（2000）、画布数量（4 块）及每段文本字节数均在主程序侧强校验，不合规节点降级为安全占位并限频回发 `warn`。
- **像素画布渲染与零泄漏释放**：共享内存像素经后台拷贝线程按行条带原子读出后异步唤醒 GPUI 界面线程，在 `ShmCanvasElement` 中增量合成 BGRA8 后备缓冲并以 1:1 物理像素（HiDPI 零模糊）提交 Metal 纹理；换帧、清零、离树、切换终端标签/工作区、收起终端与退出各出口均显式调用 `cx.drop_image` 释放不可见纹理（保持 `live_images <= 1`，收起终端时 `live_images == 0`），杜绝显存泄漏。
- **人机隔离终端边界**：工作区切换时壳层仅单向将目标 `cwd` 通过 `ViewOpen.context` 传入 `finyard.term`；伪终端输出全程留在 `finyard-term` 子进程内部并仅以像素帧绘制，主程序与任何代理插件都无法读取终端文本缓冲。
- **旧式界面清单门禁**：核心扫描用户插件目录时，若清单 `[ui]` 仍声明旧式界面文件路径（`file`），一律标记 `manifest_error` 并拒绝启动；界面层亦仅支持声明式视图。
- **给界面让出 CPU**：外部代理（`finyard-acp` 起的各种代理）启动时把自己的 CPU 优先级调低一档（`nice` 比起它的插件高 10），它们起的编译、测试跟着低，机器忙时先顾主程序和界面。系统不让调只记一行日志，不影响启动；主程序、界面线程和插件自己不降。
- **非目标与能力边界**：
  - 不提供沙箱隔离（插件进程拥有与当前用户同等的本机权限，因此用户插件须显式确认启用）；
  - 不内置 WebView 或网页渲染引擎；
  - 不强迫外部 Agent 遵守协议之外的内部行为（例如仅依赖 Agent CLI 自身开放的流式接口与配置）。
