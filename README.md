# finyard

一个纯 Rust、进程隔离的轻量桌面插件底座，核心只提供能力，业务与多智能体工作流由插件组合而成。

> A lightweight, process-isolated desktop plugin host written in Rust — core provides capabilities, plugins compose workflows (starting with multi-agent coding).

---

## 核心理念与架构特点

- **底座只提供能力，不写死业务**：核心层与纯逻辑壳层不含具体代理实现，插件管理、主题、ACP 代理接入、对话界面、工作区树、代理管理、待处理中心、终端、SSH 均以独立插件进程或纯数据主题运行（当前内置 **8 个进程插件 + 2 套主题**）。
- **纯 Rust，零 WebView / Node**：基于 **GPUI 0.3.0 + GPUI Kit 1.2.0** 原生桌面渲染（macOS Metal 加速，仅需 CommandLineTools 即可编译），无 Electron、无浏览器内核与前端打包链。
- **清晰三层解耦**：核心层（`finyard-core`）负责进程隔离、能力路由与三通道协调防自批；纯逻辑壳层（`finyard-shell`）零 GUI 依赖管理固定工作台槽位、布局持久化、主题令牌、声明式状态与共享内存画布；界面层（`finyard-app`）由 GPUI + GPUI Kit 渲染固定两栏桌面工作台。
- **固定两栏桌面工作台（偏 Orca / T3 Code）**：收敛为「固定可折叠左侧边栏（待你拍板红点入口 + 仓库/工作区/会话紧凑折叠树 + 固底代理管理与设置）+ 右侧精简顶栏与无铬主舞台 + 一键展开的按工作区隔离多标签终端（收起 / 底抽屉 / 右分屏）」，彻底拿掉旧式自由分屏调试栏与每格运维按钮，将旧插件管理与示例收拢进「设置」。
- **独立进程隔离与守护**：每个进程型插件运行在独立子进程中，通过标准输入/输出 JSON 行协议（v1）与 3 号描述符通道（`SCM_RIGHTS` 传递共享内存与连接）通信；配备独立看门进程（`finyard-watcher`）与后代追踪机制，主程序异常退出时自动回收插件进程树；插件崩溃自动重启，卡顿超时可检测且不阻塞界面线程。
- **单层插件能力依赖与人机边界**：插件通过清单声明 `provides` 与 `uses`，提供能力的插件不能再消费其他插件能力，杜绝循环依赖；多代理协作沿用 6 工具协议（`assign` / `report_result` / `report_progress` / `ask` / `escalate` / `request_approval`）与三通道防自批隔离；终端插件严守「仅供人操作，输出绝不自动发给代理」边界。
- **不侵入外部 Agent 配置**：运行外部 ACP 代理时只读现有用户/项目配置，不修改外部代理原生配置目录。

---

## 当前已落地能力

已完成底座框架、插件机制、多种外部代理的对话与协调、git 工作区总览、待处理中心、本地终端与 SSH 会话：

| 模块 | 位置 | 说明 |
|---|---|---|
| **插件协议与 SDK** | `crates/finyard-plugin` | 协议 v1 消息类型、配额常量、描述符通道（`chan`）、像素画布客户端（`surface`），以及面向 Rust 插件的异步/同步 SDK |
| **底座核心与看门进程** | `crates/finyard-core` | 单实例锁、插件目录热监听（FSEvents）、清单校验、进程生命周期管理、`finyard-watcher` 守护、后代进程追踪、连接与共享内存描述符转交、插件间调用与订阅转发、git 工作区能力（`host.worktree`）、待处理与代理协调的事件流和状态（`host.needs`、`host.coord`） |
| **纯逻辑壳层** | `crates/finyard-shell` | 零 GUI 依赖的固定工作台状态机（`workbench.rs`）、`layout.json` v2 持久化与旧版 v1 静默平滑迁移、按工作区 `wt_id` 隔离的多标签终端组、55 项主题令牌映射、关闭守护事务、通知队列、声明式状态机、共享内存画布状态机与外部探针控制协议解析 |
| **桌面界面层** | `crates/finyard-app` | 基于 GPUI 0.3.0 + GPUI Kit 1.2.0 的固定两栏工作台主程序：固定左侧边栏与精简顶栏、无铬声明式主舞台、设置页收拢（浅/深主题、5/15/30/60 分钟空闲回收热生效、旧插件管理与示例调试）、25 种声明式原语、Markdown 语法高亮与虚拟化消息流、共享内存像素画布（BGRA8 1:1 HiDPI 绘制与隐藏标签纹理即时释放 `live_images <= 1`）、中文输入法适配、确认框/通知条、原生文件选择框及虚拟屏零抢焦点测试支持 |
| **内置基础插件** | `crates/finyard-plugins` | 插件管理（`manager`，收拢至「设置 → 插件管理」：状态/启停/重启/日志/内存监控）、示例插件（`example`，收拢至「设置 → 示例与调试」）、测试工具插件（`testkit`） |
| **统一外部代理插件** | `crates/finyard-acp` | 零一等公民架构，经 ACP（Agent Client Protocol）统一提供 `agent` 能力（v1.2）：所有外部编程代理通过本机 `PATH` 自动探测、官方 ACP 注册表与本地 `agents.json` 三源平等接入并支持免重启热重载，无隐式默认代理；内置纯 Rust `freehand` 仅作为末尾普通可选兜底（见 [plugins/acp/README.md](plugins/acp/README.md) 与 [plugins/acp/REGISTRY.md](plugins/acp/REGISTRY.md)） |
| **内置智能体 `freehand`** | `crates/finyard-freehand` | 纯 Rust 的极简编程智能体，在统一外部代理插件内作为末尾可选兜底运行，绝不自动抢占默认位；支持 ChatGPT 订阅、API Key 或本地模型，默认每条命令执行前都先征询确认（见 [crates/finyard-freehand/README.md](crates/finyard-freehand/README.md)） |
| **对话界面插件** | `crates/finyard-chat` | 消费 `agent`、`host.worktree`、`host.needs`、`host.coord`（0 `provides`，严格满足人通道门禁）：主舞台干净对话流、未设默认代理显式引导、主对话流 `inline-all` 内联审批 4 类待处理卡与 6 工具多代理协作进展卡、工具调用折叠、空闲回收热同步与流式输出 |
| **工作区树与代理管理插件** | `crates/finyard-workspaces` | 同进程双声明式视图（不新增第 9 个进程）：左侧 264px 紧凑折叠树（`仓库 → 工作区 → 会话` 5 态圆点、就地建工作区/开对话与两步脏工作区清理），以及左下角完整「代理管理」面板（本机 PATH 离线重扫、官方注册表按需刷新与校验安装、本地 `agents.json` 自定义编辑、置底 `freehand` 兜底与顶栏实时热同步） |
| **待处理插件与协调工具桥** | `crates/finyard-needs` | 全局「待你拍板」总队列与操作记录查询（左上角红点实时同步）；`finyard-mcp` 是挂给外部代理的协调工具桥，严格锁定 `assign` / `report_result` / `report_progress` / `ask` / `escalate` / `request_approval` 6 个工具，结构性杜绝代理自批 |
| **本地终端插件** | `crates/finyard-term` | 基于 `alacritty_terminal`、`fontique`、`swash` 与共享内存像素画布的同目录人机隔离终端：按工作区 `wt_id` 隔离多标签组、收起后台保活并释放显存、关闭前台命令弹确认框保护；严守 0 `provides` 且无 `agent`/`host.coord`/`host.needs` 权限，输出绝不自动发给代理 |
| **SSH 插件** | `crates/finyard-ssh` | 独立主机管理与 `ssh.shell` 能力提供方（基于 `russh` + `keyring`），支持密码/私钥/ssh-agent 登录、跳板链、`known_hosts` 校验与 `~/.ssh/config` 导入 |

### 插件界面的开放范围

- 有界面的全部 7 个内置插件（插件管理、示例插件、终端、SSH、待处理、工作区、对话）统一采用声明式 JSON 协议，与第三方插件走同一条路径。
- 插件界面仅支持声明式 JSON 协议，**已完整向第三方插件开放**：清单写 `[ui]` 与 `mode = "declarative"`，插件用 JSON 描述界面树、消息流或共享内存像素画布，由 GPUI 主程序原生绘制。写法、节点和上限见 [`docs/decl-ui.md`](docs/decl-ui.md)，最小可编译示例见 `crates/finyard-plugin/examples/decl.rs`。
- 若用户目录里的插件清单仍声明旧式界面文件路径（`[ui]` 含 `file`），主程序会拒绝启用并说明改用声明式界面的指引；无界面能力插件与主题插件不受影响。

---

## 快速构建与运行

### 环境要求
- macOS（仅需 Apple CommandLineTools，无需完整 Xcode；底层进程回收、目录监听与 Metal 渲染针对 macOS 实现）
- Rust 工具链（支持 `edition = "2024"`，推荐最新 stable）
- 如需使用统一外部代理插件，所有外部 ACP 代理均通过本机 `PATH` 探测、官方 ACP 注册表或 `agents.json` 平等接入，不设隐式默认代理；内置纯 Rust `freehand` 作为末尾可选兜底无需另装外部 CLI（见 [plugins/acp/README.md](plugins/acp/README.md) 与 [plugins/acp/REGISTRY.md](plugins/acp/REGISTRY.md)）
- 如需运行 SSH 集成测试，本机需可用的 Docker（见 `docker/test-sshd/` 与 `scripts/test-sshd.sh`）

### 构建并运行

```bash
# 1. 编译工作区（首次构建需联网拉取 crates.io 依赖）
cargo build --release

# 2. 组装可直接运行的发行目录（含主程序、看门进程、协调工具桥与全部内置插件）
./scripts/stage.sh ./dist

# 3. 启动 finyard
./dist/finyard
```

数据目录默认位于 `~/Library/Application Support/finyard/`，可通过环境变量 `FINYARD_HOME` 指定独立目录以便试用或测试：

```bash
FINYARD_HOME=/tmp/finyard-demo ./dist/finyard
```

### 运行测试与检查

```bash
# 全工作区单元测试与 GPUI 交互测试
cargo test --workspace

# 架构守卫检查（零旧界面依赖、零 GPL 外部依赖、finyard-shell 零 GUI 依赖）
./scripts/check-ui.sh

# 分层壳层与 GPUI 交互回归套件（shell_ui / decl_ui / canvas_ui）
./scripts/wiring.sh

# 对话界面交互与延迟验证
./scripts/chat.sh
./scripts/chat-latency.sh

# 虚拟屏零抢焦点端到端接受度检查（默认 FINYARD_TEST_DISPLAY=virtual，隔离 FINYARD_HOME）
./scripts/accept.sh

# SSH 集成测试（需先启动本地测试容器）
./scripts/ssh.sh
```

---

## 文档导航

- [架构设计（docs/architecture.md）](docs/architecture.md)：三层架构、crate 划分、目录布局、进程隔离与守护机制、能力边界
- [声明式界面（docs/decl-ui.md）](docs/decl-ui.md)：23 种声明式节点、多行输入、虚拟化消息流与共享内存画布协议说明
- [插件协议 v1（docs/protocol.md）](docs/protocol.md)：面向多语言插件开发者的完整通信协议、配额上限、描述符通道、像素画布、插件间调用/订阅与 Rust SDK 指南
- [术语表（docs/glossary.md）](docs/glossary.md)：项目内统一使用的核心概念定义

---

## 路线图

- [x] **底座与插件机制**：主题热切换、独立进程插件、看门进程、插件管理与示例插件
- [x] **插件间能力协作与多代理对话**：`provides`/`uses` 单层依赖、调用与订阅转发、统一代理提供方与对话插件
- [x] **本地终端与 SSH 插件**：共享内存像素画布、文件描述符转交、后代追踪、本地终端与远程 SSH 会话
- [x] **统一事件记录与待处理中心**：跨会话权限审批、提问汇聚与操作记录查询，三通道防自批隔离
- [x] **多 Agent 适配与协调**：经 ACP 统一接入外部代理，跨代理交办、交回、上报与 git 工作区总览
- [x] **声明式 JSON 插件界面与全内置插件统一**：25 种原语、Markdown 语法高亮、虚拟化对话流与共享内存画布全面开放
- [x] **GPUI 0.3.0 + GPUI Kit 1.2.0 纯 Rust 原生渲染架构**：零 WebView、零外部 GUI 解释器、零 GPL 依赖，三层彻底解耦
- [x] **固定两栏工作台与零一等公民代理管理**：固定左栏折叠树 + 无铬主舞台 + 主对话流 `inline-all` 内联审批 + 按工作区隔离多标签终端 + 完整「代理管理」面板与空闲回收热生效，内置 `freehand` 收口为末尾可选兜底
- [ ] **数据库与更多开发插件**：基于 SSH 隧道的数据库查询与更多生态插件

---

## 许可证与第三方署名

- 本项目自有代码采用 **[MIT License](LICENSE)** 开源。
- 桌面渲染与基础组件采用 **GPUI + GPUI Kit**（纯 Rust 原生界面栈，工作区全部外部依赖均采用 MIT / Apache-2.0 / BSD 等宽松许可，零 GPL-only 传染性依赖）。
