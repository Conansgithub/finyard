# 接更多代理：`agents.json` 和官方 ACP 注册表

`finyard.acp` 内置 `agy`、`freehand` 两种代理（见 [README](README.md)）。包括 Claude Code（`claude-acp`）、Codex（`codex-acp`）、Pi、OpenCode 在内的其他 ACP 代理均不再随包内置，不用改代码，统一走两条路按需启用：

- 在 `agents.json` 里写一条，指到本机的程序；
- 用[官方 ACP 注册表](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json)里的（46 个以上），在 `agents.json` 里点名。

没有 `agents.json`、也没有注册表缓存时，和以前一模一样，也不联网。代码在 `crates/finyard-acp/src/registry.rs`。

## `agents.json`

放在插件的数据目录里（默认是 `~/Library/Application Support/finyard/data/finyard.acp/agents.json`），环境变量 `FINYARD_ACP_AGENTS_FILE` 可以指到别处。插件起来时读一次，改完要重启插件。

```json
{
  "registry": { "refresh": true },
  "agents": [
    { "id": "my-agent", "name": "我的代理", "command": "~/bin/my-agent", "args": ["acp"], "env": { "MY_API_KEY": "…" } },
    { "id": "codex-acp" },
    { "id": "claude-acp" },
    { "id": "goose", "command": "goose", "extra_args": ["--verbose"] },
    { "id": "freehand", "enabled": false }
  ]
}
```

`agents` 里一条管一个代理。`id` 是新的就是加一个，和内置的、注册表里的一样就是改它，没写的照原来的：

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
- `agy`（以及 `agents.json` / 注册表启用的其他代理）仍认 `FINYARD_ACP_<名字>_BIN` / `FINYARD_ACP_<名字>_ARGS` 这几个环境变量（例如 `FINYARD_ACP_AGY_BIN`），它们比 `agents.json` 优先。停用了的不受它们影响。
- 一条写得不对，那个代理照样列着，起的时候说明错在哪，不会悄悄换成原来的起法。整个文件读不懂时只剩内置的（写在 `agents.json` 里的停用也不算数），原因在插件日志里。

## 列出哪些

先是内置的，再是 `agents.json` 里的，最后是注册表里装好的，一共最多 32 个（核心的 `watch` 只收这么多）。装不下的写进日志，点名就能排到前面。

注册表里的默认不全列，因为列出来就等于准许用：别的代理也能把事交给它，而经 `npx`、`uvx` 起就是从网上现下现跑。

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

`registry::install_binary` 是给代码调的，只在明确要装时用，现在还没有界面和命令行入口。手工装：照对话里给的地址下载，核对 `sha256`，解开到它说的文件夹。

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
