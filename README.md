# finyard

一个纯 Rust、进程隔离的轻量桌面插件底座，核心只提供能力，业务与多智能体工作流由插件组合而成。

> A lightweight, process-isolated desktop plugin host written in Rust — core provides capabilities, plugins compose workflows (starting with multi-agent coding).

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)

---

## 核心理念与架构特点

- **底座只提供能力，不写死业务**：核心与界面层不含具体工作流，所有功能（包括插件管理、主题、Agent 适配、对话界面）均以插件形式运行。
- **纯 Rust，零 WebView / Node**：基于 [Slint](https://slint.dev) 桌面渲染，无 Electron、无浏览器内核与前端打包链。
- **独立进程隔离与守护**：每个进程型插件运行在独立子进程中，通过标准输入/输出 JSON 行协议（v1）通信；配备独立看门进程（`finyard-watcher`），主程序异常退出时自动回收插件进程树；插件崩溃自动重启，卡顿超时可检测且不阻塞界面线程。
- **单层插件能力依赖**：插件可通过清单声明 `provides`（提供能力）与 `uses`（使用能力），核心负责鉴权转发与状态通知；限制单层依赖（提供能力的插件不能再依赖其他插件），杜绝循环依赖。
- **不侵入外部 Agent 配置**：运行 Claude Code 等外部 Agent 时只读现有用户/项目配置，不修改 `~/.claude` 等原生配置文件。

---

## 当前已落地能力

目前 `main` 分支已完成底座框架、插件机制与 Claude Code 对话链路：

| 模块 | 位置 | 说明 |
|---|---|---|
| **插件协议与 SDK** | `crates/finyard-plugin` | 协议 v1 消息类型、配额常量，以及面向 Rust 插件的异步/同步 SDK |
| **底座核心与看门进程** | `crates/finyard-core` | 单实例锁、插件目录热监听（FSEvents）、清单校验、进程生命周期管理、`finyard-watcher` 守护、插件间调用与订阅转发 |
| **桌面界面层** | `crates/finyard-app` | 任意切分的多分区窗口与布局持久化、浅/深色主题实时切换、插件 `.slint` 界面安全校验与运行时嵌入、确认框/通知条、原生文件夹选择框、可选中多行文本组件 |
| **内置基础插件** | `crates/finyard-plugins` | 插件管理（`manager`：状态/启停/重启/日志/内存监控与主题切换）、示例插件（`example`）、测试工具插件（`testkit`） |
| **Claude Code 适配插件** | `crates/finyard-claude` | 无界面能力提供方（`provides = ["agent"]`），对接本地 `claude` CLI，支持流式事件解析、会话持久化与续接、排队/打断、权限请求与选择题转发、模型切换 |
| **对话界面插件** | `crates/finyard-chat` | 消费 `agent` 能力的对话 UI（`uses = ["agent"]`），包含会话分组列表、工作目录选择、工具调用折叠、权限/选择题交互卡片与流式输出 |

---

## 快速构建与运行

### 环境要求
- macOS（当前底层进程回收、目录监听与文件夹选择框针对 macOS 实现）
- Rust 工具链（支持 `edition = "2024"`，推荐最新 stable）
- 如需使用内置 Claude Code 插件，本机需已安装可用的 `claude` CLI

### 构建并运行

```bash
# 1. 编译工作区（首次构建需联网拉取 crates.io 依赖）
cargo build --release

# 2. 组装可直接运行的发行目录（含主程序、看门进程与内置插件二进制）
./scripts/stage.sh ./dist

# 3. 启动 finyard
./dist/finyard
```

数据目录默认位于 `~/Library/Application Support/finyard/`，可通过环境变量 `FINYARD_HOME` 指定独立目录以便试用或测试：

```bash
FINYARD_HOME=/tmp/finyard-demo ./dist/finyard
```

### 运行离线测试

```bash
# 编译全部测试目标
cargo test --workspace --no-run

# 运行核心、协议、插件与离屏 UI 单元测试
cargo test --workspace
```

---

## 文档导航

- [架构设计（docs/architecture.md）](docs/architecture.md)：分层架构、crate 划分、目录布局、进程隔离与守护机制、能力边界
- [插件协议 v1（docs/protocol.md）](docs/protocol.md)：面向多语言插件开发者的完整通信协议、配额上限、插件间调用/订阅与 Rust SDK 指南
- [术语表（docs/glossary.md）](docs/glossary.md)：项目内统一使用的核心概念定义
- [第三方代码说明（third_party/README.md）](third_party/README.md)：仓库内补丁版 `i-slint-renderer-software` 的修改说明与上游升级指引

---

## 路线图

- [x] **底座与插件机制**：多分区窗口、主题热切换、独立进程插件、看门进程、插件管理与示例插件
- [x] **插件间能力协作与 Claude Code 对话**：`provides`/`uses` 单层依赖、调用与订阅转发、Claude Code 插件与对话插件
- [ ] **本地终端与 SSH 插件**：像素画布元件、文件描述符转交、本地终端与远程 SSH 会话
- [ ] **统一事件记录与待处理中心**：跨会话权限审批、提问汇聚与全量操作日志查询
- [ ] **多 Agent 适配与协调**：接入 Codex 等更多 Agent，支持跨 Agent 交办与协作流
- [ ] **数据库与更多开发插件**：基于 SSH 隧道的数据库查询、富文本 Markdown 渲染与设置中心

---

## 许可证与第三方署名

- 本项目自有代码采用 **[MIT License](LICENSE)** 开源。
- 界面层使用 [Slint](https://slint.dev)（及仓库内附带的补丁版 `third_party/i-slint-renderer-software`），按 **Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0** 使用并保留全部上游许可声明（见 `third_party/i-slint-renderer-software/LICENSES/` 与 [third_party/README.md](third_party/README.md)）。
