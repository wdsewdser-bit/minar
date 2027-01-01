<!-- source: docs/configuration.md 6a43e24623de -->

[English](../configuration.md)

# 配置

几乎所有设置都能在设置页上改。设置存在三个地方：

- **设置页**：功能开关、档位、供应商、自动化等，存在数据库里。
- **`config.json`**：在 Minar 主目录（`~/.harness`）里，服务启动时读取。
- **环境变量**：由用到它们的进程读取。平时一个都不需要。

## 功能开关

它们显示在设置页的 `预设` 里，以及 `高级` 的功能部分里。下面的表格列出命令行所用的名字，和页面上的标签。

新会话会复制这台电脑的开关。你在设置里改了某个开关，已有的会话也跟着变，除非你给那个会话单独设过值。子代理一直用它启动时的开关。有三个开关不一样：

- `enable_browser` 在创建会话时就固定下来。
- `enable_mistake_notes` 和 `enable_turn_quota` 整台电脑只有一个值。

各列是三个预设：`ultra_saver`（`节省上下文`，默认）、`balanced`（`均衡模式`）和 `vanilla_classic`（`原生经典模式`）。

| 开关 | ultra_saver | balanced | vanilla_classic | 作用 |
|---|---|---|---|---|
| `tool_surface_mode`<br>`工具面模式` | compact_2 | classic_tools | classic_tools | `compact_2` 只给模型 `run_code` 和几个控制工具；`classic_tools` 列出每个工具 |
| `enable_skeletal_handoff`<br>`长对话自动换窗与历史压缩` | 开 | 开 | 关 | 上下文快满时压缩旧的历史，在新窗口里继续 |
| `enable_in_turn_handoff`<br>`回合内自动换窗` | 开 | 开 | 开 | 一轮很长时，可以在两次工具调用之间换窗。需要 `enable_skeletal_handoff` |
| `handoff_soft_remind_percent`<br>`换窗软提醒阈值（%）` | 空 | 空 | 空 | 从什么时候开始请助手换窗，10 到 95。空表示 Claude 上 75，其他通道 65 |
| `handoff_force_percent`<br>`自动换窗阈值（%）` | 空 | 空 | 空 | 换窗的上限，15 到 99，并且高于软提醒的值。空表示 Claude 上 90，其他通道 75 |
| `image_ttl_turns`<br>`历史图片跨窗留存轮数` | 3 | 3 | 3 | 换窗时，没有钉住的图片能保留几轮 |
| `enable_rewind_squash`<br>`检查点回退与中间步骤折叠` | 开 | 开 | 关 | 任务做完后，把两个检查点之间的尝试折叠成一段摘要 |
| `enable_rationale`<br>`回合结束后清掉旧的思考内容` | 开 | 关 | 关 | 已经结束的各轮，思考内容不再放进以后的请求 |
| `enable_thinking_tail_strip`<br>`空闲边界剥离尾部历史思考` | 开 | 开 | 关 | 会话空闲时，去掉对话记录末尾的旧思考内容 |
| `enable_inline_notes`<br>`正文要点自动记入账本` | 开 | 开 | 关 | 把回答里的 `<note>` 标记存进账本 |
| `enable_silent_preflight`<br>`文件写入静默语法预检` | 开 | 开 | 关 | 一批写入之后，检查文件的语法 |
| `enable_tier2_preflight`<br>`二层编译与类型静默预检` | 关 | 关 | 关 | 一批写入之后，再做编译或类型检查。需要 `enable_silent_preflight` |
| `enable_bash_compress`<br>`成功命令长输出自动折叠` | 开 | 开 | 关 | 命令的退出码是 0 时，超过 4 KB 的输出只显示开头和结尾。全文仍然可以查看 |
| `enable_browser`<br>`内置浏览器工具` | 开 | 开 | 开 | 提供内置浏览器 |
| `enable_web_search`<br>`网络搜索` | 开 | 开 | 开 | 搜索互联网、读取公开网页。需要 ChatGPT 账号 |
| `enable_chat_image_preview`<br>`聊天内图片与截图预览` | 开 | 开 | 开 | 在聊天里显示截图和图片。只影响显示 |
| `enable_subagents`<br>`允许派发子代理与团队协作` | 开 | 开 | 开 | 允许子代理和团队。也可以只对一个会话设置 |
| `enable_anti_slump`<br>`轻量档防滑坡保护` | 开 | 开 | 关 | 低档位反复碰到同一个错误时，帮它一把 |
| `anti_slump_mode`<br>`防滑坡接手方式` | subagent | subagent | subagent | 怎样帮：`subagent` 去问更强的模型，`borrow` 临时升高档位 |
| `soft_gate`<br>`无进展循环软提醒` | 开 | 关 | 关 | 模型重复做同样的事却没有进展时，提醒它 |
| `enable_prefetch`<br>`回答前源码切片预取` | 关 | 关 | 关 | 在模型回答之前，先找可能相关的源文件 |
| `enable_turn_quota`<br>`按回合记录订阅额度变化` | 开 | 开 | 开 | 记录每一轮用掉多少订阅额度 |
| `agy_resident`<br>`AGY 后台常驻交互进程` | 开 | 开 | 关 | 让一个 AGY 进程在两轮之间继续运行。做不到时，改为每轮启动一次 |
| `agy_gateway`<br>`AGY 本地 Gemini 原生网关` | 关 | 关 | 关 | 让 AGY 走本地的 Gemini 网关。出错时直接报告，不会退回到 CLI |

实验功能在每个预设里都是关闭的：

| 开关 | 作用 |
|---|---|
| `enable_mistake_notes`<br>`自动记错笔记` | 模型改正自己的工具错误时写一条简短的笔记，并带进新窗口。需要 `enable_skeletal_handoff` |
| `targeted_verify`<br>`写后定向测试验证工具` | 提供一个工具，运行选定的 pytest 用例，并和基准比较 |
| `trace_bundling`<br>`失败堆栈源码上下文抽取` | 输出里有堆栈信息时，附上出错行附近的源代码 |
| `proof_carrying_patch`<br>`补丁与验证证据版本绑定` | 测试所覆盖的文件改动以后，之前的通过结果不再算作证据 |
| `receipt_facts`<br>`工具执行事实摘要投影` | 在支持的命令结果里，加上改了哪些文件、验证了什么 |
| `compact_edit_ack`<br>`精简文件写入回执` | 缩短写文件的回执。在我们的评测里多用了几轮，得分没有提高 |
| `object_object_hint`<br>`脚本对象序列化提示` | 脚本输出里反复出现 `[object Object]` 时给出提示。在我们的评测里没有好处 |
| `numbered_experience`<br>`经验逐条编号保存` | 带进新窗口的工作经验逐条编号、原样保存，不再由模型每次整段重写 |
| `text_pictures`<br>`大段文字画成图片` | 把大段工具结果和换窗概要画成图片。Claude 看图的花费不到文字的一半，GPT 约为三分之二；Gemini 每张图价格固定，所以只画长文本。容易看错的部分仍附文字，满屏数字的结果保持文字。结果约 600 token 起才画，给 Claude 从约 200 token 起；不到 600 token 又带长哈希的保持文字。每个能收图的通道都生效，接口拒收图片时自动改发文字 |
| `program_pictures`<br>`写过的程序也画成图片` | 实验选项，默认关；目前在长任务里还没测出明显省钱。开启 `text_pictures` 时，所选模型写给 `run_code` 的 5,000 个字符以上的程序也会在下一次请求读到它之前画成图片，放在运行输出的上方；历史里保留文字。结果出错的程序保持文字。Claude 订阅（Agent SDK）通道需要开启轮内换窗；交互式 Claude CLI、其命令行备用通道、Codex 和 AGY 自己保存历史，保持原样 |
| `handoff_pictures`<br>`压缩上下文交接包` | 独立实验选项，默认关，从下一次换窗开始生效。支持用户图片输入的所选模型更便宜时用图片读取历史经验、已完成任务详情和旧操作；活动任务、决定、长期约束、下一步、精确文件锚点及易混数字比较保留文字。旧键名可由精确 `ledger_read` 的 `stored_keys` 字段搜索，所有原始键和值仍在。原始交接记录保留；不支持图片、找不到精确查询工具或省不下时保持文字。已压缩的当前窗口不因关闭选项而改变布局 |
| `text_picture_models`<br>`使用图片的模型` | `text_pictures` 和 `handoff_pictures` 对哪些模型生效，默认 `claude-opus-5-6` 和 `claude-sonnet-5-6`。其他模型看图可能串行、认错数字 |
| `text_picture_styles`<br>`图片的画法` | 每个模型的图片怎么画，例如 `{"claude-opus-5-6": "compact"}`。`roomy`（宽松）的行距是 16 像素，GPT 需要它，图比 `standard`（标准）大 15%；`proportional`（比例字体）让每个字母只占自己需要的宽度，图小 7%，Opus 和 Sonnet 看得差不多准；`ditto`（省略相同行首）在此基础上，把连续几行相同的开头只画一次，图小 11%，搜索结果最多小 41%，目前只有 Opus 测过；`condensed`（窄字母）连数字和标点也画窄，图小 24%，目前只有 Opus 测过；`compact`（紧凑）的字更窄，图小 8%，适合 Sonnet，但 Opus 和 GPT 看错的行约多一倍（[对照](benchmarks/README.md#选哪种画法)）。没有单独设置的模型，GPT 用 `roomy`，其他用 `standard` |

如需试用单页源码排版，启动 Minar 前设置 `MINAR_ASTRA_SINGLE_PAGE=1`，为 `gpt-6.3-astra` 开启文字转图，保留默认画法。仅对原本会转图的连续编号源码工具结果生效。短行收窄英文字母，长行沿用宽松字形，交替底色便于跟随行号。选出的排版必须放进一页，不增加折行的源码行数，同时省下至少 5% 和 24 个图块，否则沿用原版。清除环境变量后重启即可关闭。

## `config.json`

Minar 第一次启动时会写这个文件。设置页把供应商存在里面。其他字段要手动修改，然后重启服务。

如果新版本改了格式，它会更新这个文件，并把旧文件留在旁边，名字是 `config.json.bak-schema-N`，其中 N 是旧格式的编号。

| 字段 | 作用 |
|---|---|
| `providers` | 供应商，以及存放各个密钥的环境变量名。在设置页里修改 |
| `tiers` | 第一次启动时各档位的模型。以后的改动由设置页存进数据库，所以这里可能不是最新的 |
| `decision_api` | [自动档位和预取](features.md#自动档位)背后的小模型，可选。在设置页里修改 |
| `model_overrides` | 模型目录里的数据不对时，按供应商和模型改正上下文窗口、输出上限和价格 |
| `agy_context_windows` | 各个 AGY 模型的上下文窗口 |
| `agy_gateway_url` | AGY 网关的地址。优先于下面的环境变量 |
| `lan` | `enabled` 表示也在局域网上监听。`addresses` 列出 IPv4 地址，空着就自动查找。默认关闭 |
| `web_dist` | 网页构建所在的文件夹 |
| `background_on_session_end` | 删除会话或服务停止时，命令留下的进程怎样处理。`keep`（默认）：最迟一小时后结束。`stop`：立即结束。`stop_after_ttl`：最迟五分钟后结束 |

### 第一次启动时的默认值

| 供应商 | 协议 | 密钥 |
|---|---|---|
| `claude-bridge` | Claude，通过 SDK | Claude Code 的登录 |
| `agy` | AGY，通过它的 CLI | AGY CLI 的登录 |
| `anthropic` | Anthropic API | `HARNESS_KEY_ANTHROPIC`，或者在设置里输入 |
| `openai` | OpenAI Responses API | `HARNESS_KEY_OPENAI`，或者在设置里输入 |
| `deepseek` | DeepSeek API | `HARNESS_KEY_DEEPSEEK`，或者在设置里输入 |

| 档位 | 模型 | 思考强度 |
|---|---|---|
| `low` | `claude-haiku-5-5` | off |
| `med` | `claude-sonnet-5-5`，备选是 AGY 上的 `gemini-4-hydrogen` | medium，备选 high |
| `high` | `claude-opus-5-5` | high |
| `xhigh` | `claude-opus-5-5` | xhigh |

如果你用别的供应商，开始之前先在 `模型与档位` 里选好模型。

## 环境变量

要在程序启动之前设好。如果 Minar 作为服务运行，把变量写进服务的 unit 文件或启动脚本：你自己终端里的变量，传不到已经在运行的服务。每个 API 供应商还会读取你在它的设置里填写的变量。

### 路径和地址

| 变量 | 默认值 | 作用 |
|---|---|---|
| `HARNESS_HOME` | `~/.harness` | Minar 主目录 |
| `HARNESS_PORT` | 8787 | 服务的端口，也是命令行启动服务时用的端口 |
| `HARNESS_URL` | 本地服务 | 命令行要连接的服务 |
| `HARNESS_CLI_TOKEN_FILE` | 主目录里的 `cli-token` | 命令行的令牌文件 |
| `HARNESS_BROWSER_PROFILE` | 主目录里的 `browser-profile` | 内置浏览器的用户数据 |
| `HARNESS_NODE_BIN` | `PATH` 里的 `node` | Node.js 程序 |
| `HARNESS_RUN_CODE_RUNNER` | 自带的运行器 | 换用另一个 `run_code` 运行器脚本。文件必须存在 |
| `HARNESS_RESOURCE_DIR` | `harness` 程序所在的文件夹 | 放网页界面和 Minar 所用脚本的文件夹 |
| `HARNESS_AGY_BIN` | 自动查找 | AGY 程序 |
| `HARNESS_BROWSER` | 自动查找 | [浏览器工具](tools.md#浏览器)使用的程序 |
| `CLAUDE_EXE` | 自动查找 | Claude 程序 |
| `MINAR_INSTALL_DIR` | 见[支持的系统](platforms.md#安装脚本把东西放在哪里) | 安装脚本：放各个版本的文件夹 |
| `MINAR_BIN_DIR` | `~/.local/bin` | Linux 和 macOS 的安装脚本：放 `harness` 和 `minar` 命令的文件夹 |

### Claude

| 变量 | 默认值 | 作用 |
|---|---|---|
| `HARNESS_CLAUDE_API_KEY_FILE` | | 存有 API 密钥的文件。设了以后，Claude 按 API 计费，不用订阅 |
| `HARNESS_CLAUDE_OAUTH_TOKEN_FILE` | | 存有 OAuth 令牌的文件。这两个只能设一个 |
| `CLAUDE_CONFIG_DIR` | `~/.claude` | Claude 自己的目录，Minar 也用它 |

### 上下文窗口

对每个通道都有效。以 `HARNESS_CLAUDE_` 开头的旧名字（现在是 `HARNESS_`）仍然可用。

| 变量 | 默认值 | 作用 |
|---|---|---|
| `HARNESS_HANDOFF_LIMIT_TOKENS` | 会话的上下文上限 | 计算换窗比例时所用的上下文大小 |
| `HARNESS_HANDOFF_THRESHOLDS` | `{"hint":0.5,"urge":0.75,"force":0.9}` | 各条换窗线，JSON 格式。设置里的两个百分比优先。无效的值会被忽略 |
| `HARNESS_HANDOFF_COOLDOWN_REQUESTS` | 30 | 再过这么多次请求，才能再次换窗。0 表示不用等 |
| `HARNESS_HANDOFF_COOLDOWN_TOKENS` | 60000 | 或者上下文又增加了这么多 token，以先到的为准 |
| `HARNESS_HANDOFF_COST_HINT_TOKENS` | 0（关） | 实验：上下文达到这个大小后，提示它的费用 |
| `HARNESS_ECONOMIC_HANDOFF` | 关 | 实验，只用于 Claude Agent SDK：按费用决定什么时候换窗。见[窗口设计](development/window-design.md) |

### 时间限制

| 变量 | 默认值 | 作用 |
|---|---|---|
| `HARNESS_AUTO_BACKGROUND_MS` | 300000 | 一条命令最多让这一轮等多久，之后变成后台任务。最大 600000 |
| `HARNESS_MCP_CALL_TIMEOUT_MS` | 24 小时 | 来自 CLI 通道的一次工具调用 |
| `HARNESS_MCP_CATALOG_TIMEOUT_MS` | 3000 | 读取工具列表 |
| `HARNESS_MCP_HANDOFF_TIMEOUT_MS` | 60000 | 遇到热部署时，一次调用等结果等多久 |

### AGY 网关

Minar 自己启动网关，并设好其中大部分变量。手动运行网关时才用得上它们。

| 变量 | 默认值 | 作用 |
|---|---|---|
| `HARNESS_AGY_GATEWAY_URL` | `http://127.0.0.1:<AGY_GW_PORT>` | 网关的地址 |
| `AGY_GW_PORT` | 8790 | Minar 连接的端口 |
| `AGY_GW_PROXY_PORT`、`AGY_GW_FORWARD_PORT` | 18877、18878 | 网关内部使用的端口 |
| `AGY_GW_STATE` | 主目录里的 `agy-gateway` | 证书和构建好的转发程序。手动运行时是脚本旁边的 `.runtime` |
| `AGY_GW_ACCOUNTS_ROOT` | 主目录里的 `agy-accounts` | 已登录的账号 |
| `AGY_GW_BIN` | 同 `HARNESS_AGY_BIN` | AGY 程序 |
| `AGY_GW_FORWARD_EXE` | 构建在状态文件夹里 | 转发程序 |
| `AGY_GW_TLS_KEY`、`AGY_GW_TLS_CERT` | 状态文件夹里的 `tls` | 证书文件 |
| `AGY_GW_IDLE_TIMEOUT_MS` | 315000 | 数据流这么久没有动静，就放弃它 |

### 在 Windows 上部署

[在 Windows 上部署](operations/deploy-windows.md)里的脚本会读取这些变量。脚本的选项优先于变量。

| 变量 | 默认值 | 作用 |
|---|---|---|
| `HARNESS_RELEASE_ROOT` | 主目录里的 `releases` | 构建和保存各个版本的地方 |
| `HARNESS_DEPLOY_BACKUP_ROOT` | 主目录里的 `backups` | 更新之前做的数据库副本 |
| `HARNESS_DEPLOY_KEEP_BACKUPS` | `-Keep` 选项的值 | 保留多少份副本，1 到 10000 |
| `HARNESS_LAN_ADDRESS` | | 部署的服务还要监听的私有地址，用逗号分隔 |
| `CARGO_TARGET_DIR` | 版本根目录里的 `.cargo-target` | 构建输出 |
| `HARNESS_TMP_ROOT` | 主目录里的 `tmp` | 放临时文件的文件夹，`disk-check.ps1` 会统计它的大小。`-Clean` 会清空它 |
| `HARNESS_RUNS_ROOT` | 主目录里的 `runs` | `disk-check.ps1` 会统计大小的文件夹 |

### 排查问题和构建

| 变量 | 作用 |
|---|---|
| `HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX` | 设为 0，把[固定指令](channels.md#openai固定指令)放回 `instructions` 字段 |
| `HARNESS_CLAUDE_EVENT_TRACE` | 一个文件，每个 Claude 事件的类型和大小会追加到里面，不含内容 |
| `HARNESS_DEV_TARGET` | 网页开发服务器连接的服务。默认：`http://127.0.0.1:8787` |
| `HARNESS_BUILD_COMMIT_OVERRIDE` | 构建时写进程序的提交号 |

其他 `HARNESS_*` 变量（`HARNESS_MCP_ENDPOINT`、`HARNESS_MCP_TOKEN`、`HARNESS_CLAUDE_CHANNEL`、`HARNESS_PTY_*` 等）是 Minar 用来给自己的子进程传数据的，不要设置。
