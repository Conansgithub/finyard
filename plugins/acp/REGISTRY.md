# 接更多代理：三源平等接入、`agents.json` 与官方 ACP 注册表

`finyard.acp` 采用**零一等公民**架构：不在代码里把任何外部 CLI 写死为默认特权项；内置纯 Rust `freehand` 仅作为目录末尾的普通可选兜底（`builtin_fallback`），绝不抢占默认位（见 [README](README.md)）。

所有外部 ACP 代理统一经三个平等来源接入：

1. **本机登录 shell `PATH` 自动探测**：启动与刷新时扫描登录 `PATH`，命中即平等列出，不设任何隐式默认；
2. **官方 ACP 注册表**（`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`）：按需刷新 24 小时缓存并经 SHA-256 校验安装到数据目录；
3. **本地 `agents.json`**：声明自定义代理、覆盖参数与启停状态，并持久化用户显式设置的 `default_backend`。

没有 `agents.json`、也没有注册表缓存时默认绝不联网。代码在 `crates/finyard-acp/src/{backend,registry,engine}.rs`。

## `agents.json`

放在插件的数据目录里（默认是 `~/Library/Application Support/finyard/data/finyard.acp/agents.json`），环境变量 `FINYARD_ACP_AGENTS_FILE` 可以指到别处。除手工编辑外，也可直接调用 `agent` 能力的 4 个 v1.2 管理方法（`catalog` / `refresh_catalog` / `install_backend` / `configure_backend`）原子写盘并即时热重载，无需重启插件，运行中的会话不受中断。

```json
{
  "default_backend": "pi-acp",
  "registry": { "refresh": false },
  "agents": [
    { "id": "my-agent", "name": "我的代理", "command": "~/bin/my-agent", "args": ["acp"], "env": { "MY_API_KEY": "…" } },
    { "id": "codex-acp" },
    { "id": "claude-acp" },
    { "id": "goose", "command": "goose", "extra_args": ["--verbose"] },
    { "id": "freehand", "enabled": false }
  ]
}
```

顶层可选字段 `default_backend` 持久化用户显式选定的默认代理名（兼容旧版无此字段的 `agents.json`）；省略或为 `null` 时表示未设置默认代理，调用 `start` 且未传 `backend` 会返回 `no_default_backend`。

`agents` 里一条管一个代理。`id` 是新的就是加一个，和已探测项、注册表项或兜底项 `freehand` 一样就是改它，没写的照原来的：

| 字段 | 作用 |
|---|---|
| `id` | 必填。小写字母、数字、`.`、`_`、`-`，字母或数字开头，最长 64 个字符。就是 `start` 的 `backend` |
| `enabled` | `false` 停用，内置的也能停。默认 `true` |
| `name` | 给人看的名字 |
| `command` | 起哪个程序。只写名字的在登录 shell 的 `PATH` 里找，否则写完整路径（可以用 `~/`） |
| `args` | 换掉原来的参数。经 `npx`、`uvx` 起的，包名那一段不算在内 |
| `extra_args` | 接在参数后面 |
| `env` | 另设的环境变量，同名的盖过注册表里的 |

| `registry` 的字段 | 作用 |
|---|---|
| `refresh` | `true`：插件起来时，缓存过了 24 小时就在后台拿一次新的注册表。默认 `false`，不联网 |
| `all` | `true`：注册表里的全列出来。默认 `false`，只列装好的和点名的 |

- 密钥写在 `env` 里，不要写在 `args` 里：每次启动会把参数记进插件日志，环境变量的值不记。
- 注册表里有和内置的同名的，用内置的。要换成别的程序，在这里给它写 `command`。
- `freehand` 在插件里跑，没有命令行：`args`、`extra_args` 对它没用，`env` 只给它跑的命令用，API Key 写在它自己的 `api_keys.json` 里。写了 `command` 就换成那个程序，和别的代理一样照 ACP 起。
- 任意外部代理均认 `FINYARD_ACP_<名字>_BIN` / `FINYARD_ACP_<名字>_ARGS` 这几个环境变量（`<名字>` 为大写且 `-` 转 `_`，例如 `FINYARD_ACP_PI_ACP_BIN`），它们比 `agents.json` 优先。停用了的不受它们影响。
- 一条写得不对，那个代理照样列着，起的时候说明错在哪，不会悄悄换成原来的起法。整个文件读不懂时只剩内置兜底（写在 `agents.json` 里的停用也不算数），原因在插件日志里。

## 列出哪些

按「`agents.json` 显式声明 → 已安装与本机 `PATH` 探测到的外部代理（按名称字典序平等排列）→（若开启 `registry.all`）其余注册表项 → 末尾内置兜底 `freehand`」合并，一共最多 32 个（匹配核心 `host.coord/watch` 上限）。装不下的写进日志，点名就能排到前面。

注册表里的未安装 `npx`/`uvx` 项默认不全列，因为列出来就等于准许跨代理 `assign` 调用，而经 `npx`、`uvx` 起就是从网上现下现跑。

## 运行期热重载管理方法（`agent` v1.2）

桌面工作台左下角「代理管理」面板直接消费以下 4 个管理方法，全部操作均免重启热生效：

- `catalog`：纯只读，绝不联网、绝不拉起外部进程；返回 `default_backend`、`path_ready`、`registry_cached_at`、`max_backends`、`active_count` 与完整 `items` 目录；
- `refresh_catalog`：接收 `{"fetch_registry": bool}`（默认 `false`），后台单飞重扫登录 `PATH`，按需刷新官方注册表缓存，完成后热重载后端表、广播最新 `info` 并重新同步 `host.coord/watch`；
- `install_backend`：接收 `{"id": "...", "allow_unverified": bool}`（默认 `false`），后台调用 `install_binary()` 经 SHA-256 校验安装官方注册表程序包并即时热重载（无 SHA-256 校验和时界面须先弹出模态确认框）；
- `configure_backend`：支持 `op` 为 `set_default` / `set_enabled` / `upsert_custom` / `remove_custom`，校验后原子写回 `agents.json` 并热重载，停用或删除当前默认代理时自动清空 `default_backend`；`upsert_custom` 支持可选 `"preserve_env": true` 在编辑时保留已隐藏的原有环境变量；运行中的旧会话不受中断。

## 注册表里的怎么起

`agents.json` 里给了 `command` 的用它。没给的，每次起的时候看本机有什么，按先后挑：

1. 装在数据目录 `bin/<id>/<版本>/` 里的程序。注册表出了新版、还没装的，接着用最近装的那版；
2. `PATH` 里和注册表的 `cmd` 同名的程序。`node`、`python` 这类解释器不算；
3. `npx -y <包> <参数>`；
4. `uvx <包> <参数>`；
5. 都没有：会话的 `state` 是 `broken`，对话里写明缺 `npx` 还是 `uvx`、程序包的下载地址、`sha256`、解开到哪。

没点名、只因为装好了才列出来的，只走第 1 步。列出代理、挑怎么起都不下载、不运行任何东西。

经 `npx`、`uvx` 头一次起要先下包，60 秒没接好会停掉，再发一句会重试。

## 装程序包

通过 `agent` 能力的 `install_backend` 方法（底层调用 `registry::install_binary`）在用户明确触发时安装，不会静默自动下载。

它做的事：只从 `https://` 下载，核对 `sha256`（注册表没给的不装，除非调用方明确允许），在临时文件夹里解开、查完再整个改名过去。认 `.tar.gz`、`.tar.bz2`、`.zip` 和没打包的程序。
包里有绝对路径、`..`、符号链接、硬链接、设备文件的整个不装。哪一步不成都不留下东西，原来装好的不动。

## 缓存

注册表存在数据目录的 `registry-cache.json`，权限 `0600`，带着拿到的时间，先写临时文件再改名。拿不到新的、拿到的读不懂，接着用旧的；旧的也没有，就只有内置的和写了 `command` 的能起。
后台拿到新的以后，已经列出来的代理下次起就用新的，不用重启插件。

下载用系统的 `curl`，参数固定：`-q --proto =https --tlsv1.2 -fsSL --globoff --max-time 15 --max-filesize 2097152 --url <网址>`。转到明文 `http` 的不跟，不读 `~/.curlrc`（`-q`），网址里的 `[]`、`{}` 不展开（`--globoff`）。

## 不收的

`agents.json` 和注册表用同一套规矩：

- `id`、版本号会当文件夹名用，不合规矩的不要；
- 命令、参数、环境变量名里有 0 字节或别的控制字符的不要；
- 不许设的环境变量：`LD_*`、`DYLD_*`、`ORCA_*`、`FINYARD_*`、`CLAUDECODE`、`CLAUDE_CODE_*`、`PATH`；
- 注册表里的网址只认 `https://`，`cmd` 不许是绝对路径、不许有 `..`；
- `npx`、`uvx` 的包名只认包名加版本，网址、git 地址、本机路径不认。

注册表里不合规矩的只丢那一条、那一种起法，别的照用。以后多出来的字段不管。

## 测试

```sh
cargo test -p finyard-acp --test registry   # 离线，联网的那一步换成假的
```
