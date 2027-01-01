<!-- source: docs/channels.md 4413620ae8c0 -->

[English](../channels.md)

# 通道

通道是 Minar 连接模型的方式。几个通道可以同时用：每个档位有一个主模型，需要的话再加一个备选模型，每个会话也可以单独选模型。通道在设置的 `供应商与账户` 里配置。

| 通道 | 登录方式 | 怎么付费 | 系统 |
|---|---|---|---|
| [API 供应商](#api-供应商) | API 密钥 | 按用量付给供应商 | 全部 |
| [ChatGPT](#chatgpt) | ChatGPT 账号 | 用你的订阅 | 全部 |
| [Claude](#claude) | Claude Code 的登录，或者 API 密钥 | 用你的订阅，或者按用量 | 全部 |
| [AGY](#agy) | 在 AGY CLI 里登录的 Google 账号 | 用你的 AGY 套餐 | 全部 |

改完之后点 `重新检测`。列表会显示通道能不能连上、提供哪些模型。

## API 供应商

选择 `添加原生 API 供应商`，填写名称、地址和协议：

| 协议 | 用于 |
|---|---|
| `OpenAI responses` | OpenAI Responses API，以及第三方 Responses 兼容接口 |
| `OpenAI chat` | OpenAI Chat Completions，以及众多与它兼容的服务 |
| `Anthropic` | Anthropic Messages API |
| `DeepSeek` | DeepSeek API |

- **密钥**：直接输入密钥，或者填写环境变量名。输入过的密钥不会再显示出来：Windows 上存在凭据管理器里，Linux 和 macOS 上存在只有你的用户能读的文件里。环境变量要在服务启动之前设好。
- **模型**：打开 `自动获取模型列表` 后，Minar 会向供应商查询有哪些模型。你也可以手动添加模型 ID，重新获取列表时它们会保留。
- **附加参数**：两个 `自定义请求参数…` 输入框给每个请求加上 JSON 字段，一个对整个供应商生效，一个对单个模型生效，例如 `{"service_tier":"flex"}`。由 Minar 管理的字段（例如消息和工具）不能替换。不要把密钥写在这里。
- **模型数据不对**：如果某个模型的上下文窗口或价格不对，在 [`config.json`](configuration.md#configjson) 里用 `model_overrides` 改正。

如果要删除的供应商还有档位或会话在用，Minar 会先把它们列出来。它们要换一个模型才能发下一条消息：Minar 绝不会自己换到别的供应商。

### OpenAI：固定指令

在 OpenAI 官方 Responses API 上使用 `gpt-6.3-astra`、`gpt-6.2-astra` 和 `gpt-6.2-sol` 时，Minar 把每次都一样的固定指令作为第一条消息发送，而不是放在 `instructions` 字段里。OpenAI 能缓存这个位置，长会话因此更省钱：在我们的测试里，每个请求没命中缓存的输入从约 10,000 个 token 降到 3 个。这项默认开启。要关闭，给服务设置 `HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX=0`，然后重启。其他接口、其他模型、ChatGPT 账号和子代理不受影响。

## ChatGPT

直接使用你的 ChatGPT 订阅，不需要 API 密钥，也不需要别的程序。登录方式有 `用浏览器添加账号`、`用设备码添加账号` 和 `从 Codex 导入`（复制 Codex CLI 的登录），也可以运行 `harness chatgpt login`。单独登录比复制好：两个程序共用一份登录时，可能会让对方的令牌失效。

OpenAI 没有把这个接口开放给其他程序，也没有相关文档。它随时可能改变或停用，那时请改用 API 密钥。

- **多个账号**：有几个就加几个，可以手动切换。打开 `自动轮换账号` 后，额度用完时 Minar 会换到另一个账号，并跳过正在冷却或需要重新登录的账号。
- **Fast**：请求优先处理，会多用你的额度。可以选 `关`、`仅 Team 号`（默认）或 `所有号`。请求是否真的被优先处理，由 OpenAI 决定。
- **`∞ 持续模式`**：`gpt-6.3-astra` 的一个附加思考强度，登录的账号提供它时才会显示，适合长任务。Minar 不会用别的强度代替它：如果 OpenAI 拒绝请求，你会看到错误。
- **思考**：较长的思考会显示标题，很短的思考大多不显示，因为回答不会停下来等标题写完。
- **连接**：对话的第一次请求走 HTTPS，之后 Minar 保持一条 WebSocket 连接，只发新增的内容，所以回答开始得更快，对话越长越明显。WebSocket 连不通时（例如有些代理不支持），全部走 HTTPS。

## Claude

安装官方 Claude Code CLI，用 `claude auth login` 登录。然后在 `Claude 通道` 下面选择使用方式：

| 选项 | 作用 |
|---|---|
| `SDK（默认）` | 使用官方 Agent SDK，几乎所有人都该选它 |
| `SDK + 自定义标识` | 同上，但请求里写的是 Minar 的名字，不是默认的名字 |
| `交互式 CLI（实验）` | 操控交互式的 Claude CLI。只能在 Windows 上用，属于实验功能 |

**思考**：用两个 SDK 选项时，Opus 5.6 和 Sonnet 5.6 会在思考的同时显示短标题，可以看到它们正在做什么。它们也能给出更长的摘要，但每段都要等思考结束才出现。想看摘要，就给服务设置环境变量 `CLAUDE_CODE_EXTRA_BODY`，值为 `{"thinking":{"type":"adaptive","display":"summarized"}}`，然后重启服务。

**用 API 密钥**：把 `HARNESS_CLAUDE_API_KEY_FILE` 设为一个文件，里面只写密钥，然后重启服务。之后 Claude 按 API 计费。`HARNESS_CLAUDE_OAUTH_TOKEN_FILE` 的作用相同，用的是 OAuth 令牌。两个只能设一个。

**交互式 CLI**：需要 Windows、Python 3，还要单独登录一次：在项目目录里打开 PowerShell，运行下面两行，登录，并确认信任这个目录。

```powershell
$env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"
claude
```

这个通道要等文字全部写完才显示。它不能接收图片，不能在一轮进行中接收消息，不能回到以前的消息，不能分叉会话，也不能做缓存保活。以 `/`、`!`、`#` 或 `@` 开头的消息会被拒绝。会话不能在这个通道和另外两个之间转移。

无论选哪一种，用程序自动使用订阅都可能受供应商条款限制。依赖它之前请先读条款。

## AGY

安装官方 AGY CLI，用 `agy login` 登录。Minar 会自己找到这个程序；要用另一个，设置 `HARNESS_AGY_BIN`。

有两个[功能开关](configuration.md#功能开关)影响它怎样运行：

- `agy_resident` 让一个 AGY 进程在两轮之间继续运行，回答开始得更快。如果做不到，Minar 就每轮启动一次 AGY。
- `agy_gateway` 让请求经过本地网关，不经过 CLI。默认关闭，见下文。

### AGY 网关

网关是可选的，给高级用户使用。它让 Minar 直接控制请求，还能在额度用完时在几个 Google 账号之间切换（`AGY 账号池`）。为此，它在你的电脑上解密 AGY CLI 和 Google 之间的流量。这可能违反供应商的条款，给你的账号带来风险。

- 发布的安装包里没有它，请[从源码构建 Minar](getting-started.md#从源码构建)。
- 第一次使用时需要 [Go](https://go.dev)，用来构建它的转发程序。
- 你要提供一张系统信任的证书，适用于 `cloudcode-pa.googleapis.com` 和 `daily-cloudcode-pa.googleapis.com`，以 `leaf.crt` 和 `leaf.key` 为文件名放在 `~/.harness/agy-gateway/tls` 里。
- 它不会退回到 CLI。网关的错误会原样显示。

它的环境变量列在[配置](configuration.md#agy-网关)里。

## Codex 伴侣

这是一个独立的面板：把一条提示词发给本机安装的 Codex，显示 `gpt-6.3-astra` 在持久模式下的回答。它看不到你的会话、你的文件和 Minar 的工具，也不会改变会话的模型。平时请用 ChatGPT 通道。

要启用它，在 Minar 的主目录里建一个 `codex-persistent.json`，把尖括号里的说明换成绝对路径：先是 codex 程序，再是已经登录的 Codex 配置目录。

```json
{
  "enabled": true,
  "codex_bin": "<absolute path to the codex program>",
  "codex_home": "<absolute path to a Codex profile that is signed in>"
}
```

- 这个 Codex 配置目录要专门留给它用，里面的配置文件必须是空的。
- 面板只出现在同一台电脑的浏览器里。先点 `检测支持`，再点 `开始持续推理`。
- 一条提示词最多 8 KB，面板只保留回答的前 64 KB。结果不会存进 Minar。
- 如果服务在运行途中停止，就无法知道结果。Minar 不会重新发送这条提示词。
