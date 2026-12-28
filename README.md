# finyard

一个纯 Rust、进程隔离的轻量桌面插件底座，核心只提供能力，业务与多智能体工作流由插件组合而成。

> A lightweight, process-isolated desktop plugin host written in Rust — core provides capabilities, plugins compose workflows (starting with multi-agent coding).

---

## 核心理念与架构特点

- **底座只提供能力，不写死业务**：核心与界面层不含具体工作流，所有功能（包括插件管理、主题、Agent 适配、对话界面、终端、SSH）均以插件形式运行。
- **纯 Rust，零 WebView / Node**：基于 **GPUI + GPUI Kit** 原生桌面渲染（macOS Metal 加速，仅需 CommandLineTools 即可编译），无 Electron、无浏览器内核与前端打包链。
- **清晰三层解耦**：核心层（`finyard-core`）负责进程隔离与能力路由，纯逻辑壳层（`finyard-shell`）零 GUI 依赖管理布局/主题/声明式状态/画布同步，界面层（`finyard-app`）由 GPUI + GPUI Kit 负责渲染与平台交互。
- **独立进程隔离与守护**：每个进程型插件运行在独立子进程中，通过标准输入/输出 JSON 行协议（v1）与 3 号描述符通道（`SCM_RIGHTS` 传递共享内存与连接）通信；配备独立看门进程（`finyard-watcher`）与后代追踪机制，主程序异常退出时自动回收插件进程树；插件崩溃自动重启，卡顿超时可检测且不阻塞界面线程。
- **单层插件能力依赖**：插件可通过清单声明 `provides`（提供能力）与 `uses`（使用能力），核心负责鉴权转发与状态通知；限制单层依赖（提供能力的插件不能再依赖其他插件），杜绝循环依赖。
- **不侵入外部 Agent 配置**：运行 Claude Code 等外部 Agent 时只读现有用户/项目配置，不修改 `~/.claude` 等原生配置文件。

---

## 当前已落地能力

已完成底座框架、插件机制、多种外部代理的对话与协调、git 工作区总览、待处理中心、本地终端与 SSH 会话：

| 模块 | 位置 | 说明 |
|---|---|---|
| **插件协议与 SDK** | `crates/finyard-plugin` | 协议 v1 消息类型、配额常量、描述符通道（`chan`）、像素画布客户端（`surface`），以及面向 Rust 插件的异步/同步 SDK |
| **底座核心与看门进程** | `crates/finyard-core` | 单实例锁、插件目录热监听（FSEvents）、清单校验、进程生命周期管理、`finyard-watcher` 守护、后代进程追踪、连接与共享内存描述符转交、插件间调用与订阅转发、git 工作区能力（`host.worktree`）、待处理与代理协调的事件流和状态（`host.needs`、`host.coord`） |
| **纯逻辑壳层** | `crates/finyard-shell` | 零 GUI 依赖的布局切分树、主题令牌映射、关闭守护事务、通知队列、声明式状态机（离树草稿、消息流、光标状态）、共享内存画布状态机与外部探针控制协议解析 |
| **桌面界面层** | `crates/finyard-app` | 基于 GPUI + GPUI Kit 的桌面主程序：任意切分的多分区窗口与稳定分区号持久化、浅/深色主题实时切换、全部 23 种声明式 JSON 组件、Markdown 语法高亮与虚拟化消息流、共享内存像素画布（BGRA8 1:1 HiDPI 绘制与纹理零泄漏释放）、中文输入法适配、确认框/通知条、原生文件与文件夹选择框及虚拟屏测试支持 |
| **内置基础插件** | `crates/finyard-plugins` | 插件管理（`manager`：状态/启停/重启/日志/内存监控与主题切换）、示例插件（`example`）、测试工具插件（`testkit`） |
| **Claude Code 适配插件** | `crates/finyard-claude` | 无界面能力提供方（`provides = ["agent"]`），对接本地 `claude` CLI，支持流式事件解析、会话持久化与续接、排队/打断、权限请求与选择题转发、模型切换 |
| **统一外部代理插件** | `crates/finyard-acp` | 经 ACP（Agent Client Protocol）接 `agy`、Claude Code 等多种编程代理的能力提供方；一个会话一个代理进程，一次性交办交回即停，长期会话空闲到点自动停、说话就唤醒，会话记录落盘可续接（见 [plugins/acp/README.md](plugins/acp/README.md)）。讲 ACP 的别的代理不用改代码：写进 `agents.json`，或者从官方 ACP 注册表里点名（见 [plugins/acp/REGISTRY.md](plugins/acp/REGISTRY.md)） |
| **内置智能体 `freehand`** | `crates/finyard-freehand` | 纯 Rust 的极简编程智能体，就在统一外部代理插件里跑，不用装命令行工具；用 ChatGPT 订阅、API Key 或本机的模型，默认每条命令跑之前都先问（见 [crates/finyard-freehand/README.md](crates/finyard-freehand/README.md)） |
| **对话界面插件** | `crates/finyard-chat` | 消费 `agent` 能力的对话 UI，同时接多个提供方：会话分组列表、选代理与工作区、空闲时长设置、工具调用折叠、权限/选择题交互卡片与流式输出 |
| **工作区总览插件** | `crates/finyard-workspaces` | 按「等你、在干活、等别的代理、空闲、已停」看全部会话；登记仓库，为任务建独立的 git 工作区并就地开对话，安全清理 |
| **待处理插件与协调工具桥** | `crates/finyard-needs` | 权限请求、代理提问、请求批准与异常集中回答，另有操作记录查询；`finyard-mcp` 是挂给外部代理的 MCP 服务，只有交办、交回、汇报、提问、上报、请求批准 6 个工具，没有批准类工具 |
| **本地终端插件** | `crates/finyard-term` | 基于 `alacritty_terminal`、`fontique`、`swash` 与共享内存像素画布的本地/远程终端，支持中文输入、选中复制粘贴、回滚、关闭前确认及按分区记忆工作目录 |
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
- 如需使用内置 Claude Code 插件，本机需已安装可用的 `claude` CLI
- 如需使用统一外部代理插件，本机需已安装并登录对应的代理：`agy`，或 `claude` 加它的 ACP 桥 `claude-agent-acp`；内置的 `freehand` 不用另装（见 [plugins/acp/README.md](plugins/acp/README.md)）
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

- [x] **底座与插件机制**：多分区窗口、主题热切换、独立进程插件、看门进程、插件管理与示例插件
- [x] **插件间能力协作与 Claude Code 对话**：`provides`/`uses` 单层依赖、调用与订阅转发、Claude Code 插件与对话插件
- [x] **本地终端与 SSH 插件**：共享内存像素画布、文件描述符转交、后代追踪、本地终端与远程 SSH 会话
- [x] **统一事件记录与待处理中心**：跨会话权限审批、提问汇聚与操作记录查询
- [x] **多 Agent 适配与协调**：经 ACP 统一接入外部代理，跨代理交办、交回、上报与 git 工作区总览
- [x] **声明式 JSON 插件界面与全内置插件统一**：23 种组件、Markdown 语法高亮、虚拟化对话流与共享内存画布全面开放
- [x] **GPUI + GPUI Kit 纯 Rust 原生渲染架构**：零 WebView、零外部 GUI 解释器、零 GPL 依赖，三层彻底解耦
- [ ] **更多外部代理**：接入 Codex 等，统一提供方替换 `finyard-claude`
- [ ] **数据库与更多开发插件**：基于 SSH 隧道的数据库查询与设置中心

---

## 许可证与第三方署名

- 本项目自有代码采用 **[MIT License](LICENSE)** 开源。
- 桌面渲染与基础组件采用 **GPUI + GPUI Kit**（纯 Rust 原生界面栈，工作区全部外部依赖均采用 MIT / Apache-2.0 / BSD 等宽松许可，零 GPL-only 传染性依赖）。
