<!-- source: docs/development/architecture.md 4fb39928822c -->

[English](../../development/architecture.md)

# 架构

这一页是代码的地图，写给想改 Minar 的人：运行哪些程序，代码的每个部分做什么，从你的消息到回答之间发生了什么。

项目叫 Minar。在代码里，crate、程序、环境变量和主目录都叫 `harness`。

| 主题 | 一句话 |
|---|---|
| [程序](#程序) | 一个服务；其他都是客户端或子进程 |
| [代码](#代码) | 十一个 Rust crate、网页界面，以及几个 Node.js 程序 |
| [从消息到回答](#从消息到回答) | 一轮是怎样走完的 |
| [存储](#存储) | 事件日志在 SQLite 里，大的内容存成文件 |
| [提示缓存](#提示缓存) | 为什么窗口只在末尾增长 |
| [访问控制](#访问控制) | 一个请求要通过哪些检查 |
| [改什么，从哪里开始](#改什么从哪里开始) | 常见的改动先打开哪个目录 |

## 程序

`harness serve` 是服务。它保存所有会话，和模型通信，运行工具。网页界面和终端命令都是客户端：它们显示服务发来的内容，自己不保存状态。

```mermaid
flowchart TB
    Web["浏览器里的网页界面"]
    TUI["harness tui、chat、run"]
    Server["harness serve"]
    API["模型 API"]
    Runner["脚本运行器"]
    Claude["Claude 桥接程序"]
    Agy["agy"]
    Proxy["工具代理"]
    Mcp["MCP 服务器"]
    Shell["命令和后台服务"]
    Browser["Chrome 或 Edge"]

    Web <-->|HTTP 和 WebSocket| Server
    TUI <-->|HTTP 和 WebSocket| Server
    Server <-->|HTTPS| API
    Server <-->|标准输入输出| Runner
    Server <-->|标准输入输出| Claude
    Server <-->|标准输入输出| Agy
    Claude <--> Proxy
    Agy <--> Proxy
    Proxy <-->|本机 HTTP| Server
    Server <-->|标准输入输出| Mcp
    Server --> Shell
    Server <-->|DevTools 协议| Browser
```

| 程序 | 作用 | 代码 |
|---|---|---|
| 脚本运行器 | 在单独的 Node.js 进程里运行 `run_code` 工具的 JavaScript | `runners/run-code` |
| Claude 桥接程序 | 驱动官方的 Claude Agent SDK，见[协议](claude-bridge-protocol.md) | `bridge/claude` |
| `agy` | 官方的 Antigravity 命令行工具，由服务直接启动 | `crates/providers/src/agy_bridge` |
| 工具代理 | 让 Claude 和 AGY 用上 Minar 的工具，把每次调用转给服务 | `bridge/mcp` |
| AGY 网关 | 可选的本地网关，见[通道](../channels.md#agy-网关) | `sidecars/agy-gateway` |
| MCP 服务器 | 你在设置里填写的服务器 | `crates/tools` |

在 Windows 上，部署脚本还能多启动一个程序：看管进程 keeper。子进程和连向模型的连接都由它持有。热更新时，旧服务在安全点停下，新服务接手，工作不中断。keeper 从不打开数据库。见[在 Windows 上部署](../operations/deploy-windows.md)。keeper 在 Linux 和 macOS 上也能运行，但那里没有安装它的脚本。

## 代码

服务和终端命令用 Rust 写成。每个 crate 只依赖下表中排在它上面的 crate：

| Crate | 目录 | 内容 |
|---|---|---|
| `harness-types` | `crates/types` | 共用的数据类型：消息、事件、接口的方法、功能开关、档位 |
| `harness-process` | `crates/process` | 启动子进程，查找主目录和安装的文件，与 keeper 的接口 |
| `harness-store` | `crates/store` | SQLite 数据库、它的迁移、大的内容、用量记录 |
| `harness-context` | `crates/context` | 组装模型收到的文字。全是纯函数：不碰文件、网络和时钟 |
| `harness-tools` | `crates/tools` | 文件工具、命令、后台任务、浏览器、`run_code`、MCP 客户端 |
| `harness-providers` | `crates/providers` | 各个通道：API 协议、ChatGPT 登录、Claude 和 AGY。还有保存的密钥 |
| `harness-runtime` | `crates/runtime` | 运行会话：档位、步骤、窗口、回退、缓存保活 |
| `harness-server-core` | `crates/server-core` | 登录和配对、网络地址、错误类型、系统状态 |
| `harness-server-export` | `crates/server-export` | 为客户端读取存下来的事件，断线之后也能接上；还测量预取的效果 |
| `harness-server` | `crates/server` | HTTP 和 WebSocket 接口，把上面的一切连起来 |
| `harness-cli` | `crates/cli` | `harness` 程序：命令、配置、终端客户端、keeper |

`crates/server-fixture-test` 里只有一个测试用的辅助工具。

分成几个部分的模块，是一个 `<name>.rs` 文件加上旁边的 `<name>` 目录，文件是入口。大多数文件的开头几行说明了代码做什么。

crate 里的这些目录值得了解：

| 目录 | 内容 |
|---|---|
| `crates/runtime/src/actor` | 会话本身。每个会话的状态归一个任务独有，所以里面什么都不用加锁 |
| `crates/runtime/src/rewind` | 回退、撤销文件改动、缩小窗口 |
| `crates/server/src/rpc` | 接口的方法，每个主题一个文件 |
| `crates/server/src/runtime_bridge` | 这些方法具体做的事：轮次、工具、审批、子代理、自动化、用量 |
| `crates/server/src/bridge_mcp` | 工具代理背后的端点，供 Claude 和 AGY 使用 |
| `crates/store/migrations` | 数据库结构，一组编了号的 SQL 文件 |

其余的不是 Rust：

| 目录 | 内容 |
|---|---|
| `web` | 网页界面：SolidJS、TypeScript、Vite。`web/src/features` 里每个主题一个目录，例如时间线或设置 |
| `bridge`、`runners`、`sidecars` | 上表里的 Node.js 程序。AGY 网关还有一部分用 Go 写成 |
| `scripts` | 部署、维护和检查 |
| `scripts/bench` | 测量用的工具，见[评测工具](benchmarks-tools.md) |

## 从消息到回答

1. **发送**：客户端调用 `turn.send` 方法。凡是会改变东西的调用都带一个 ID。如果连接断开，客户端把调用重发一次，服务认得这个 ID，就不会做两遍。
2. **接收**：服务检查设备的权限、附件和模型，把消息存成一个事件，再交给会话。
3. **提前查找**：如果开了[预取](../features.md#预取)，Minar 会在工作目录里找和消息相关的代码，加到消息里。
4. **选择模型**：由会话的[档位](../features.md#档位)决定，除非你或助手为这一轮另选了别的。
5. **组装请求**：它由指令、前面窗口的摘要、账本和当前窗口的对话组成。
6. **询问模型**：回答一段一段到达，立刻发给所有客户端。如果模型调用工具，Minar 就运行工具，加上结果，再问一次。这样一个来回叫一步。
7. **结束**：模型不再调用工具时，Minar 存下用量和一个检查点。如果窗口快满了，就准备好下一个窗口。

用 Claude 和 AGY 时，第 6 步在官方程序里进行：什么时候再问模型，由它决定。但它的工具调用仍然经过 Minar，所以审批、文件历史和后台任务在每个通道上都一样。各通道的不同之处，见[通道](../channels.md)。

工具运行之前，服务会检查它的参数，以及是否需要你[审批](../features.md#审批)。文件工具在每次改动的前后，都会保存文件的内容。正因为这样，以后才能回退。

## 存储

发生的一切都是事件：一条消息、一次工具调用、一次审批、一处文件改动。每个事件属于一个流，通常就是一个会话，并得到流里的下一个编号。会话、消息和用量等表，在写入事件的同一个事务里更新，所以它们总是一致。

- 服务用一个连接写入，另外八个连接只读。
- 超过 32 KiB 的内容不放在数据库里，而是存成 `blobs` 文件夹里的文件，以内容的 BLAKE3 哈希命名。如果用 gzip 压缩至少能省下十分之一，文件就压缩存放。数据库的那一行记着内容的长度，文件比这个长度短，就是压缩过的。
- 客户端订阅一个会话，先收到它的当前状态，再收到每个新事件。断线之后，从断开的地方继续。
- 服务启动时，会执行还没有执行过的迁移。它记着每个迁移的校验和，如果执行过的迁移被改动，就拒绝启动。所以已经发布的迁移文件绝不能修改，要新加一个。

[备份](../operations/backup.md)和[存储空间](../operations/storage.md)从用户的角度介绍数据文件夹。

## 提示缓存

请求里供应商已经见过的部分，收费低得多。这个部分到第一个不同的字符为止。所以窗口只在末尾增长：在窗口中途改动前面的消息、工具列表或指令，会让下一个请求变贵。

因此，凡是会缩短对话的事，例如折叠旧图片或做摘要，都等到新窗口才做。例外很少，例如回到以前的某个点。规则和背后的数字，见[窗口设计](window-design.md)。

## 访问控制

一个请求依次通过这些检查：

1. **地址**：服务在这台电脑上监听；如果你允许，也在所在网络的私有地址上监听。请求从哪一边进来，由连接决定，绝不看请求头。
2. **设备**：每个客户端都有一个令牌。同一网络里的设备通过配对得到它。它的权限是 `read`、`send`、`approve`、`manage` 和 `exec` 中的若干项。
3. **审批**：助手的操作如果需要你同意，就会等你回答。

这能防止失误，也能挡住网络里的陌生人。但它不能把有恶意的模型和你的电脑隔开：见[安全](../../../SECURITY.zh-CN.md)。

## 改什么，从哪里开始

| 改动 | 从这里开始 |
|---|---|
| 新的 API 协议或通道 | `crates/providers`，然后是 `crates/server/src/runtime_bridge` 里登记供应商的地方 |
| 新工具，或者改一个工具 | 工具本身在 `crates/tools`，调用和审批在 `crates/server/src/runtime_bridge` |
| 接口的新方法 | 名字在 `crates/types`，路由在 `crates/server/src/rpc`，代码在 `crates/server/src/runtime_bridge` |
| 新的功能开关 | `crates/types`，然后是 `web` 里的设置页 |
| 新的表或列 | 在 `crates/store/migrations` 里新建一个文件 |
| 模型读到的内容 | `crates/context` 和 `crates/runtime` |
| Claude 会话 | `bridge/claude` 和 `crates/providers/src/claude_bridge`，也就是[协议](claude-bridge-protocol.md)的两端 |
| 页面上的文字或布局 | `web` |

检查改动的命令，见[测试](testing.md)。
