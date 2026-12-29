# 外部代理插件（`finyard.acp`）

一个插件接多种外部编程代理。代理经 ACP（Agent Client Protocol，标准输入输出上一行一条 JSON-RPC）对接，会话、排队、权限卡片、空闲回收都由插件统一管。
插件没有界面，提供 [`agent` 能力 v1.2](../../docs/protocol.md)，代码在 `crates/finyard-acp`。

## 零一等公民与三源平等接入

`finyard.acp` 不在代码里把任何外部 CLI 写死为内置特权默认项。所有外部编程代理统一通过以下三个平等来源接入（总量受 `MAX_BACKENDS = 32` 守卫，匹配 `host.coord/watch` 上限）：

1. **本机登录 shell `PATH` 自动探测**：启动与刷新时扫描登录 shell 的 `PATH`，对照已缓存官方注册表的可执行名与离线常见 ACP CLI 探测表（覆盖 `agy`、`claude-acp`、`codex-acp`、`gemini-cli`、`goose`、`opencode`、`pi-acp` 等），自动过滤 `node`/`python` 等解释器黑名单，按名称字典序平等列出；
2. **官方 ACP 注册表**：支持按需刷新 24 小时缓存（`registry-cache.json`）与 SHA-256 校验安全安装（`install_backend`）；默认不静默联网，未安装且未点名的 `npx`/`uvx` 项不自动暴露给跨代理 `assign`；
3. **本地 `agents.json`**：支持新增/修改/停用任意自定义 ACP 代理，并持久化用户显式选定的 `default_backend`。

内置纯 Rust 智能体 `freehand` 完整保留，作为列表末尾的普通可选兜底（`source = "builtin_fallback"`），**绝不自动占默认位**；未显式设置默认代理时，`start` 若未传入 `backend` 会返回 `no_default_backend` 明确错误与引导文案，绝不静默拿列表首项顶替。完整配置与管理方法见 [REGISTRY.md](REGISTRY.md)。

- 可执行文件在登录 shell 的 `PATH` 里找。找不到、没登录时会话的 `state` 是 `broken`，原因和办法写在对话里。
- 登录、模型、权限规则、代理自己挂的 MCP 服务都和终端里一样。插件不写 `~/.claude`、`~/.gemini` 等外部代理原生配置目录。
- 作为通用宿主隔离护栏，从宿主继承来的 `FINYARD_*`、`ORCA_*`、`CLAUDECODE`、`CLAUDE_CODE_*` 环境变量不传给代理。

环境变量可以改起法（`<名字>` 为大写的后端 ID，连字符转下划线，例如 `PI_ACP`；`freehand` 没有可执行文件，前两个对它没用）：

| 变量 | 作用 |
|---|---|
| `FINYARD_ACP_<名字>_BIN` | 用这个可执行文件，不在 `PATH` 里找 |
| `FINYARD_ACP_<名字>_ARGS` | 换掉全部参数，写成字符串的 JSON 数组，例如 `["acp"]` |
| `FINYARD_MCP_BIN` | 协调工具桥 `finyard-mcp` 在哪 |

## 内置的 `freehand`

极简的编程智能体：一个循环、一个 `bash` 工具、一份模型自己能改的上下文。核心在 [`crates/finyard-freehand`](../../crates/finyard-freehand/README.md)，那里写着全部设置；接进来的一层是 `src/freehand.rs`。

- 起会话时 `backend` 写 `freehand`。设置、钥匙、会话都在本插件数据目录的 `freehand/` 里：`config.json` 选模型，`api_keys.json` 放 API Key，`FINYARD_FREEHAND_*` 环境变量盖过 `config.json`。每次起会话时读，改了不用重启插件。
- 用 ChatGPT 订阅：在对话里发 `/login`，浏览器里同意。退出发 `/logout`。
- **没有沙箱，每条命令跑之前都问**：允许（只这一次）、以后都允许（卡片上写明允许的是什么，只管这个会话）、拒绝。没人答就一直等，不会自己跑。设置里的 `allow` 可以写明哪些开头的不用问。
- 协调工具直接连核心的套接字，不用 `finyard-mcp`。没有能批准、能回答的工具。
- 没有代理进程，一个会话是一个线程；停了就只剩磁盘上的。命令各自一个进程组，打断、停、插件退出都连后代一起收；插件被强杀时，守着命令的小进程把那一组收掉。
- 模型改了自己的上下文，对话里记成一条 `Context`，写明前后各多少 token。

## 什么时候停代理进程

| 会话 | 什么时候停 |
|---|---|
| 一次性交办（`start` 带 `ephemeral: true`） | 这一轮交回就停，对话记录留着 |
| 长期会话 | 空闲满 15 分钟（900 秒） |

- 空闲时长用 `set_policy` 改，马上生效：不带 `conv` 改默认（之后新起的会话用，桌面工作台「设置 → 常规与回收」5/15/30/60 分钟档位直接热调用该接口并持久化至 `acp.json`），带了只改那一个。`start` 的 `idle_stop_secs` 可以只给新会话定。范围是 1 到 86400 秒，没有「永不停」。
- 下面几样**有一样就不停**，一次性交办也一样：这一轮还没完、有权限卡片没答、有后台任务在跑、有排着的话。
- 工具调用一直没报收尾的，去看它起的进程还在不在：在就算后台任务，接着等；都不在了，在对话里记一笔，不再等。
- 停的顺序：关标准输入等它自己退（5 秒）→ `SIGTERM`（3 秒）→ 强杀。每个代理自己一个进程组，它起过的子进程一并收掉。
- 自己脱离出去、父进程又马上退了的后代，插件看不到它是谁起的。代理退了以后再请主程序收一遍（`host.procs` 的 `reap`），主程序一直跟着每个后代，认得出来。
- 插件自己被强杀时来不及走上面几步：每个代理另有一个很小的守护进程（`finyard-acp-guard`），插件一没就把代理那一组收掉。
- 停了以后过 5 分钟（`unload_secs`）把条目从内存卸掉，要看时再从磁盘读。

## 唤醒

给停着的会话发一句话就会重新起代理，续上原来的会话。结果记成一条 `note`，不会悄悄丢上下文：

| `what` | 意思 |
|---|---|
| `woke` | 接上了原来的会话。代理和它的 MCP 服务都重新启动过，写明用了几秒 |
| `context_lost` | 原来的会话接不上，开了新的，代理不记得前面的话，写明原因 |
| `mcp` | 有 MCP 服务断开了。断的是协调工具的，下一句话之前重启代理、重新挂上；有后台任务在跑、有卡片没答时先不重启 |
| `exited`、`broken` | 代理自己退了、起不来 |
| `resumed` | 插件重启过，上次没做完的那一轮断在哪 |
| `model` | 换模型的结果 |
| `error` | 这一轮出错的原因、对话记录存不进磁盘 |

## 协调通道

核心在 `start`、`send` 的参数顶层放 `coord_env` 时，插件给代理挂一个叫 `finyard-coord` 的 MCP 服务，令牌只经这个服务的环境变量交过去。
令牌不进日志、对话记录和任何事件；代理自己把它说出来，也先换成 `<redacted>`。

插件报上来以后调 `host.coord` 的 `watch`，说清能起哪些代理，之后核心把东西交过来（`deliver`）。没接上就隔一会儿再试，不会从此不说话；核心明说不给的（`denied`）才不再试。

| 核心交来 | 怎么做 |
|---|---|
| `task` 交办 | 指明会话的送进那个会话；没指明的按 `backend` 新开一个一次性的。只说了工作区、没说文件夹的，用 `host.worktree` 找 |
| `reply` 下文、`answer` 人的回答 | 送进那个会话，停着的唤醒，在忙的排队 |
| `permit` 权限卡的回答 | 代次、轮次和现在的卡对得上才交给代理，对不上回 `stale` |

- 一句话先压着，核心记下 `delivered` 以后才说给代理。会话不在的回 `no_conv`，不会说送到了。
- 同一份（`id` 一样）再来，只再确认一次，不做第二遍。排着的这种话人撤不掉。
- 代理给的权限选项再多，待处理里只有最多三个：「允许」（只这一次）、「以后都允许」（代理给了才有，卡片上写明允许的是什么）、「拒绝」。
- 做着交办的代理自己退了、起不来，会进待处理（`exited`），由人定接着做还是不做。

`finyard-mcp` 依次在这几处找：`FINYARD_MCP_BIN`、本插件的 `bin/`、`needs` 插件的 `bin/`、`finyard` 可执行文件旁边（`.app` 里是 `Contents/MacOS/`）。都没有就在对话里说一声，别的照常。

## 数据

都在插件自己的数据目录里，文件夹是 `0700`、文件是 `0600`，只有本人能读写：`convs/<会话>.jsonl` 是对话记录（只往后加），`convs.json` 是会话列表，`acp.json` 是默认时长和记住的模型列表。

## 再接一种

- 会讲 ACP 的：不用改代码，通过本机 `PATH` 自动探测、官方注册表或 `agents.json` / `configure_backend` 即可即时热重载接入，见 [REGISTRY.md](REGISTRY.md)。
- 不讲 ACP 的（直连 API 之类）：实现 `src/driver.rs` 的 `Driver`，把模板的 `open` 指过去。引擎不用改，`src/freehand.rs` 就是这样接的。没有可执行文件的把 `inside` 写成 `true`。

## 测试

```sh
cargo test -p finyard-acp                       # 离线，用 fake-acp 和脚本代理；freehand 用本机的假模型服务器
cargo test -p finyard-workspaces --test coord   # 离线，接真的核心、finyard-mcp、待处理插件走一遍
cargo test --release -p finyard-acp --test plugin -- --nocapture memory_budget   # 常驻内存
cargo test -p finyard-acp --test real -- --ignored --nocapture --test-threads 1  # 真代理，要联网、用本机的登录和额度
```

插件自己的常驻内存（发行版，Apple 芯片）：空载约 2 MB；10 个空闲会话，代理都开着时约 5 MB，全回收后约 4 MB。代理进程的内存不算在里面：外部 ACP 代理连同子进程常达 200 MB 以上，所以闲着的要停。

`freehand` 没有代理进程，下面就是全部（同样是发行版）：10 个会话都开着约 4.5 MB；第一次走 https 要装上系统的根证书，之后约 8.4 MB，会话全停了约 8 MB。正在跑的命令另算。
