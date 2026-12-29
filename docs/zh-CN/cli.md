<!-- source: docs/cli.md 5275924c6cd3 -->

[English](../cli.md)

# 命令行

只有一个程序 `harness`（Windows 上是 `harness.exe`），它既是服务，也是终端界面和命令行客户端。在这里做的一切，网页界面里也看得到：所有客户端操作的是同一批会话。

| 命令 | 作用 |
|---|---|
| `harness` | 终端界面，等同于 `harness tui` |
| `harness serve` | 启动服务 |
| `harness chat` | 逐行聊天 |
| `harness run "PROMPT"` | 做一个任务，然后退出 |
| `harness sessions` | 列出会话 |
| `harness session` | 新建、修改或读取一个会话 |
| `harness settings` | 显示设置 |
| `harness chatgpt` | 登录 ChatGPT |
| `harness cache-keepalive` | 显示或修改缓存保活 |
| `harness backup verify` | 检查备份副本 |
| `harness vacuum` | 压缩数据库 |
| `harness ops` | 列出、清理或退回部署过的版本（Windows） |
| `harness deploy --hot` | 切换到准备好的版本 |
| `harness keeper` | 部署好的服务背后的看管进程，由脚本启动 |
| `harness --help` | 帮助。`harness help COMMAND` 显示某个命令的选项 |
| `harness --version` | 版本号 |

在终端里，输出会对齐并带颜色。把 `NO_COLOR` 设成任意值就不用颜色。输出到管道或文件时没有颜色，每行的格式也保持脚本熟悉的样子。

## 使用哪个服务

客户端命令（`tui`、`chat`、`run`、`sessions`、`session`、`settings`、`chatgpt`、`cache-keepalive`）都接受这些选项：

| 选项 | 作用 |
|---|---|
| `--url URL` | 要使用的服务。不写时先看 `HARNESS_URL`，再用 `http://127.0.0.1:8787` |
| `--no-autostart` | 没有服务在运行时，不要启动一个 |

- **本地服务**：如果默认的本地端口没有回应，客户端会在后台启动一个服务：`harness serve --no-open`，或者[部署脚本](operations/deploy-windows.md)为这个端口装好的版本。登录是自动的。
- **远程服务**：第一条命令会要求输入配对码，请在那个服务的网页界面里生成。凭据存在 Minar 主目录的 `cli-token` 里，只对应一个地址。要连第二个服务，把 `HARNESS_CLI_TOKEN_FILE` 指向另一个文件。

### 停止后台的服务

由客户端启动的服务，在你关掉终端以后还会继续运行。它的输出在 Minar 主目录的 `logs/cli-serve.out` 和 `logs/cli-serve.err` 里，进程 ID 在 `logs/cli-serve-8787.pid` 里，其中 8787 是端口。结束这个进程，服务就停了：

```bash
kill $(cat ~/.harness/logs/cli-serve-8787.pid)                      # Linux、macOS
```

```powershell
Stop-Process -Id (Get-Content ~/.harness/logs/cli-serve-8787.pid)   # Windows
```

### 服务的地址

地址里只能有 `http` 或 `https`、主机名和端口，不能带路径、用户名或密码。用不加密的 `http` 连接另一台机器时，客户端会警告你，因为配对码和令牌会以明文传输。

## `harness serve`

在 `127.0.0.1:8787` 上启动服务，并用默认浏览器打开网页界面。

| 选项 | 默认值 | 作用 |
|---|---|---|
| `--port PORT` | `HARNESS_PORT` 或 8787 | 监听的端口 |
| `--no-open` | 关 | 不打开浏览器 |
| `--data-dir DIR` | `~/.harness/data` | 数据库和保存的文件 |
| `--auth-dir DIR` | `~/.harness` | 这台电脑的主密钥 |
| `--config FILE` | 上述目录里的 `config.json` | 配置文件 |
| `--web-dist DIR` | 自动查找 | 网页构建所在的文件夹 |
| `--lan` | 关 | 也在这台电脑的私有网络地址上监听；如果存过地址，就只用存下的 |
| `--lan-address IP` | | 在这个私有 IPv4 地址上监听。可以重复，最多 8 个地址 |
| `--save-lan` | 关 | 把这次启动用的地址存进 `config.json`，以后启动时不加选项也在这些地址上监听。地址变了就再用一次：它会重新查找，除非用 `--lan-address` 指定 |
| `--host HOST` | | 额外接受请求里的这个主机名。可以重复 |
| `--origin ORIGIN` | | 额外接受来自这个网页源的请求。可以重复 |
| `--keeper-ipc ENDPOINT` | | 连接到 keeper（看管进程）。由部署脚本设置 |

`~` 代表你的用户目录。设了 `HARNESS_HOME`，就用它代替 `~/.harness`。局域网的用法见[开始使用](getting-started.md#在手机上使用)；把服务开放给其他机器之前，先读[安全](../../SECURITY.zh-CN.md)。

## `harness tui`

全屏终端界面。不带选项时打开最近的会话。在脚本或管道里请用 `run` 或 `chat`。

对话占大部分位置。终端至少有 90 列宽时，会话列在旁边；更窄时按 F7 列出会话。最后两行显示会话的状态和当前可用的按键。回答里的标题、列表、表格和代码都会排好版。每个工具前有一个标记：`✓` 完成，`✗` 失败，`–` 已停止，运行时标记会动。

和服务的连接断开时，屏幕内容和草稿都会保留，客户端会自己重新连接。

| 选项 | 作用 |
|---|---|
| `--session ID` | 打开这个会话 |
| `--new` | 在当前目录新建会话 |
| `--cwd DIR` | `--new` 使用的目录 |

| 按键 | 作用 |
|---|---|
| Enter | 发送。一轮正在进行时，消息排队等待 |
| Shift+Enter、Alt+Enter、Ctrl+J | 换行。Linux 和 macOS 上的很多终端把 Shift+Enter 当作普通的 Enter，在那里请用另外两个 |
| Up、Down | 在输入框的各行之间移动 |
| Alt+Up、Alt+Down | 切换会话 |
| Ctrl+N | 新建会话 |
| Page Up、Page Down | 滚动一页。回答变长时，正在看的内容留在原处 |
| F1 | 帮助 |
| F2 | 显示或隐藏思考内容 |
| F3、F4、F5 | 选择模型、思考强度、档位 |
| F6 | 显示设置（只读） |
| F7 | 查找会话 |
| Tab，然后按 1、2 或 3 | 回答审批：允许一次、总是允许、拒绝。Up 和 Down 滚动请求的内容 |
| 在列表里输入文字 | 筛选列表。用 Up、Down 和 Enter 选择 |
| Esc | 关闭打开的对话框 |
| Ctrl+C | 停止这一轮。再按一次退出 |
| Ctrl+Q | 退出 |

## `harness chat`

在普通终端里聊天。不带选项时继续最近的会话。选项和 `tui` 相同。

| 输入 | 作用 |
|---|---|
| `/help` | 列出这些命令 |
| `/settings [SECTION]` | 显示设置 |
| `/approve once`、`always` 或 `reject` | 回答审批。`1`、`2` 和 `3` 也可以 |
| `/exit` | 离开 |
| Ctrl+C | 停止这一轮。再按一次离开 |

## `harness run`

运行一条提示词，然后退出。不带 `--session` 时，在当前目录新建一个会话。

```bash
harness run "Find out why the tests fail"
harness run "Continue with the next step" --session SESSION_ID
harness run "Summarize the open changes" --json --no-stream
```

| 选项 | 作用 |
|---|---|
| `--session ID` | 继续这个会话 |
| `--json` | 输出事件，而不是回答。每行一个 JSON 对象 |
| `--no-stream` | 和 `--json` 一起用：不输出正在写的文字，只保留完成的事件 |

不带 `--json` 时，最后的回答写到标准输出，进度、审批和警告写到标准错误。

命令会一直等到任务结束。如果服务自己接着做，例如换到新的上下文窗口，或者后台任务有了结果，命令也会等到那时。只剩等待时按 Ctrl+C，命令会退出，后台任务继续运行。

有审批请求时，命令在标准输入上等待 `/approve once`、`/approve always` 或 `/approve reject`。标准输入已经关闭时，请求会被拒绝，所以脚本绝不会卡住。如果不想被询问，先用合适的策略新建会话（见 [`session`](#harness-session)）。

**JSON 输出**：每一行都是一个 JSON-RPC 通知。带 `"method":"event"` 的行是一个存下来的事件：名字在 `params.type` 里（例如 `run.started`、`tool.state`、`message.finalized`、`permission.requested`、`run.finished`），内容在 `params.data` 里。带 `stream.snapshot` 和 `stream.delta` 的行是正在写的文字。

**退出码**

| 代码 | 含义 |
|---|---|
| 0 | 成功 |
| 1 | 运行失败，或者连不上服务 |
| 2 | 用法不对 |
| 3 | 审批被拒绝，或者超时 |
| 4 | 额度用完，已经暂停。服务以后会自己继续，不要把任务再发一遍 |
| 130 | 被中断 |

## `harness sessions`

在终端里显示会话表格，最近用过的在前。输出到管道或文件时，每行一个会话，用制表符分隔，第一行是列名：ID、状态、是否归档、最后活动时间、标题和目录。最多列出 500 个会话，更早的可以在网页界面里找到。

## `harness session`

```bash
harness session create --cwd path/to/project --title "Fix the login" --tier high
harness session set SESSION_ID --tier med --effort medium
harness session get SESSION_ID
```

| 命令 | 输出 |
|---|---|
| `session create` | 新会话的 ID |
| `session set ID` | 一条确认 |
| `session get ID` | 会话的全部信息，JSON 格式 |

| 选项 | 用于 | 作用 |
|---|---|---|
| `--cwd DIR` | create | 项目目录。默认是当前目录 |
| `--title TITLE` | create、set | 标题 |
| `--tier TIER` | create、set | `low`、`med`、`high` 或 `xhigh` |
| `--effort EFFORT` | create、set | 思考强度：`off`、`low`、`medium`、`high`、`xhigh`、`max` 或 `persistent`。支持哪些，由模型决定 |
| `--policy POLICY` | create、set | `default`：需要许可的操作每次都问；`auto_edits`：允许修改文件；`auto_approve`：全部允许 |
| `--no-auto-tier` | create、set | 固定档位和思考强度 |
| `--features KEY=VALUE` | create、set | 为这个会话修改一个[功能开关](configuration.md#功能开关)。有多个时用逗号隔开，或者重复这个选项 |
| `--features-json JSON` | create、set | 同上，写成 JSON 对象 |
| `--json` | create、set | 输出服务的完整回应 |

## `harness settings`

```bash
harness settings
harness settings providers --json
```

显示服务的设置。它不改任何东西，也不显示密钥。可以指定的部分有：`features`、`tiers`、`decision`、`providers`、`mcp`、`devices`、`usage`、`appearance`。要改设置，请用网页界面。

## `harness chatgpt`

| 命令 | 作用 |
|---|---|
| `chatgpt login` | 用浏览器登录。`--device` 显示一个代码，在另一台设备上输入；对远程服务总是用这种方式 |
| `chatgpt import` | 从服务所在电脑的 `~/.codex/auth.json` 复制 Codex CLI 的登录 |
| `chatgpt status` | 显示账号和登录状态。输出到管道或文件时是 JSON |
| `chatgpt logout` | 退出登录 |

## `harness cache-keepalive`

不带参数时，输出[缓存保活](context.md#缓存保活)的设置，输出到管道或文件时是 JSON。带一个 JSON 对象时，修改里面给出的字段：

```bash
harness cache-keepalive '{"max_idle_keepalives":0}'
```

PowerShell 7 可以直接用这一行。Windows 较旧的 shell 要在每个内层引号前加反斜杠，`--features-json` 也一样：

```powershell
harness cache-keepalive '{\"max_idle_keepalives\":0}'    # Windows PowerShell 5.1
harness cache-keepalive "{\"max_idle_keepalives\":0}"    # cmd.exe
```

## 维护命令

| 命令 | 作用 |
|---|---|
| `harness backup verify --snapshot-db FILE --session-id ID` | 检查数据库副本里的一个会话。见[备份](operations/backup.md) |
| `harness vacuum --data-dir DIR` | 重写数据库，腾出磁盘空间。先停止服务，并留出数据库两倍大小的空闲空间。见[存储空间](operations/storage.md) |
| `harness ops list [--keep N]` | 列出部署过的版本 |
| `harness ops clean [--keep N] [--yes]` | 显示会删除哪些旧版本。加上 `--yes` 才真的删除 |
| `harness ops rollback COMMIT` | 回到还在磁盘上的某个版本 |
| `harness deploy --hot RELEASE --keeper-ipc ENDPOINT` | 让 keeper 切换到准备好的版本 |
| `harness keeper status ENDPOINT [ID]` | keeper 的状态，或者某一次部署的状态 |
| `harness keeper preflight RELEASE DATA_DIR CONFIG` | 检查能不能不重启就切换到某个版本 |
| `harness keeper run ENDPOINT --brain RELEASE -- SERVE_OPTIONS` | 启动一个看管服务的 keeper |
| `harness build-commit` | 输出程序是从哪个提交构建的，供部署脚本使用 |

`ops` 只能在 Windows 上用。它运行仓库里的脚本，所以要在仓库里运行，或者传入 `--repo PATH`。它还接受 `--home PATH`、`--release-root PATH` 和 `--port PORT`。见[在 Windows 上部署](operations/deploy-windows.md)。

退出码 0 表示成功，2 表示用法不对，其他都表示失败。
