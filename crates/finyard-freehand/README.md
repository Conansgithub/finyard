# 极简智能体核心（`finyard-freehand`）

一个循环、一个 `bash` 工具、一份模型自己能改的上下文，全是 Rust，不起任何脚本运行时。
做法参考 [microsoft/FreeHand](https://github.com/microsoft/FreeHand)（MIT）：系统提示只描述机制，不写工作流程；上下文交给模型自己管；每轮末尾给它一行用量。
这里是另写的实现，没有用它的代码，也不带它的界面。

在 finyard 里它是外部代理插件的内置后端 `freehand`，接法见 [`plugins/acp/README.md`](../../plugins/acp/README.md)。这个包自己没有界面，不认识插件协议，可以单独测。

## 一轮怎么走

1. 看 `transcript.json` 有没有被模型改过：改过、形状对，就照它的版本发；改坏了，用回上一份，告诉它为什么。
2. 把上下文发给模型，边收边把字交出去。
3. 跑它要的命令，结果接上，再接一行仪表，回到第 1 步。它不再调工具，这一轮就完了。

仪表是这样一行（token、花费是这个会话累计的，不知道价钱时没有花费）：

```text
[meter] round 3 | context 12,345 / 400,000 tokens | in 45,678 (cached 40,000) out 1,234 | $0.1234 | 8.4s this round, 2.1min total
```

## 模型和接口

设置在私有目录的 `config.json`。在 finyard 里，私有目录是外部代理插件数据目录下的 `freehand/`。文件可以没有：默认有 `gpt-6.2-sol`、`gpt-6.3-astra`、`claude-opus-5-6`、`claude-sonnet-5-6` 四个可选。

```json
{
  "model": "local",
  "models": [
    {"id": "local", "model": "qwen3-coder", "api_base": "http://127.0.0.1:11434/v1", "protocol": "chat", "context_window": 32000},
    {"id": "gpt-6.2-sol", "reasoning_effort": "high"},
    {"id": "claude-opus-5-6"}
  ],
  "allow": ["git status", "git diff", "ls"]
}
```

每个模型能写的，写在最外层就是默认模型的：

| 字段 | 意思 | 不写时 |
|---|---|---|
| `id`、`name`、`model` | 选模型时的值、给人看的名字、发给对方的名字 | 都用 `id` |
| `protocol` | `responses`、`chat`、`anthropic` | `claude-` 开头的走 `anthropic`；写了 `api_base` 的走 `chat`；别的走 `responses` |
| `api_base` | 网关地址。外网的只能是 `https`，本机、内网的可以是 `http` | 两家官方的 |
| `auth` | `auto`、`chatgpt`、`api_key`、`none` | `auto`：登录过 ChatGPT 的用订阅（只发给 OpenAI 官方地址），否则找 API Key；本机网关可以没有钥匙 |
| `api_key_env` | 钥匙的名字 | `OPENAI_API_KEY` 或 `ANTHROPIC_API_KEY` |
| `reasoning_effort`、`max_output_tokens`、`context_window` | 思考力度、一次最多输出、窗口 | 认得的模型有窗口，别的不发、不知道 |
| `price` | `{"input":…,"cached":…,"cache_write":…,"output":…}`，每 100 万 token 多少美元 | 官方地址上认得的模型有价目 |
| `anthropic_version` | 请求头 `anthropic-version` | `2023-06-01` |

只写在最外层的：`model`（默认用哪个）、`compact`（平时就压缩，默认关）、`compact_at`（用到窗口的几成压，默认 0.8）、`proxy`（`http://主机:端口`）、`allow`（不用问就能跑的命令开头）。
环境变量盖过文件：`FINYARD_FREEHAND_` 加 `MODEL`、`PROTOCOL`、`API_BASE`、`API_KEY_ENV`、`AUTH`、`EFFORT`、`CONTEXT_WINDOW`、`MAX_OUTPUT_TOKENS`、`PROXY`、`COMPACT`。

会话中途可以换模型，换到别的接口也行：对话转成新接口的格式，旧模型私有的思考不带过去。限流（429）、对方出错（5xx）、断线会等一会儿再试，最多 7 次，等的时间每次加倍。

## 钥匙

- **ChatGPT 订阅**：在对话里发 `/login`，浏览器里同意。走 OpenAI 给本机应用的公开流程（[文档](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)）：PKCE、本机回环回调、核对 ID 令牌的签名。换账号发 `/login new`，退出发 `/logout`。
- **API Key**：先看环境变量，再看私有目录的 `api_keys.json`：`{"OPENAI_API_KEY": "…"}`。从访达打开的程序看不到 shell 里设的变量，所以要有这个文件。写在 `config.json` 里的不认。这个文件要是真的文件，符号链接不认；里面写着的名字，命令的环境变量里也去掉。

令牌只存在私有目录的 `chatgpt.json`。钥匙不进命令的环境变量；命令打印出来的、模型说出来的，先换成 `[redacted]` 再给人看、再给模型、再存盘。不读也不写 `~/.freehand`、`~/.codex` 这些别的程序的目录。

## `bash` 工具

- 参数：`command`、`timeout_s`（默认 120 秒）、`detach`（放到后台，当场回来，做完了下一次告诉模型）。
- 每条命令自己一个进程组，CPU 优先级降 10（`nice`），`ORCA_*`、`FINYARD_*`、`CLAUDECODE`、`CLAUDE_CODE_*` 和放钥匙的环境变量不带过去。
- 超时、打断、会话收掉：整组先 `SIGTERM`，0.3 秒后强杀，连后代一起。打断时后台的也停。命令自己退了、留在组里的进程也收，要留着跑就用 `detach`。
- 输出超过 24 KiB 的只给模型头、尾两截，全文存进 `out/`，一条最多 32 MiB，留最近 40 份。

**没有沙箱**：命令用的是你自己的权限。靠的是每条命令跑之前问人：可以允许这一次、以后都允许、拒绝。「以后都允许」只管一模一样的命令；写法简单、开头是 `git`、`cargo`、`npm` 这类加子命令的，管同一个开头、选项都是批过的。

## 上下文

一个会话一个文件夹 `sessions/fh-…/`：`transcript.json` 是模型能改的那一份，`last_good.json` 是上一份好的，`transcript.rejected.json` 是改坏了的，`state.json` 是用量和批过的命令。都先写在旁边再换过去，文件 `0600`、文件夹 `0700`。

- 只删调用不删结果、不是 JSON、对方不收的，都退回上一份好的。
- 压缩平时不开。快满了（窗口的 95%）、对方说装不下了，才请模型写一份摘要换掉前面的，最近的原样留着，原文存在 `archive-N.json`。
- 不在说话的时候，内容不在内存里。

## 协调工具

会话带着核心下发的令牌时，多 6 个工具：`assign`、`report_result`、`report_progress`、`ask`、`escalate`、`request_approval`。直接连核心的 Unix 套接字，不起 `finyard-mcp`。
没有能批准、能回答的工具。令牌不给模型看，不进环境变量，不存盘。

## 测试

```sh
cargo test -p finyard-freehand   # 全离线：模型、登录都是本机假的
```

ChatGPT 订阅那条路是照公开文档写的，只对着假服务器测过，没有用真账号走过。
