<!-- source: README.md 1097dceb2811 -->

[English](README.md)

# Minar

Minar 是运行在你自己电脑上的编程助手。你在浏览器、终端或手机上说要做什么，它来读写文件、运行命令、检查结果。它可以用你的 Claude 或 ChatGPT 订阅、AGY 命令行，也可以用 API 密钥，几种方式能同时使用。

Minar 是为一个人和这个人的设备做的。网页界面有英文和中文，终端界面和命令行是英文。

![一个会话：中间是对话，右边是改动的文件](docs/images/session-zh.png)

## 它能做什么

- **长任务**：模型的上下文快满时，Minar 会开一个新窗口，带上你说过的话、当前进展和下一步。账本记下不能丢的内容。见[上下文](docs/zh-CN/context.md)
- **到处都是同一个会话**：在浏览器里开始，用手机看进度，到终端里接着做。关掉页面，工作照常进行。
- **按任务选模型**：从快到强分四个档位，每档还有一个备选模型，主模型连不上时使用。见[档位](docs/zh-CN/features.md#档位)
- **一次完成多步**：助手会写一小段程序，在一次调用里完成搜索、修改和测试，省时间也省 token。见[工具](docs/zh-CN/tools.md)
- **帮手**：子代理同时处理任务的不同部分，可以各做各的，也可以组成有任务板的团队。见[子代理](docs/zh-CN/features.md#子代理)
- **回退**：可以回到你的任何一条消息，退对话、退文件或两者都退；也可以开一个分支，试另一种做法。见[回退](docs/zh-CN/features.md#回退)
- **先问你**：改文件、运行命令之前，Minar 会先征求你同意。哪些事可以不问，由你决定。见[审批](docs/zh-CN/features.md#审批)
- **定时与限额**：按计划启动任务，查看每一轮的用量，在订阅额度用完之前暂停。见[自动化](docs/zh-CN/features.md#自动化)

## 快速开始

需要 [Node.js](https://nodejs.org) 22.18 或更高版本。

1. 安装 Minar。Windows 上打开 PowerShell：

   ```powershell
   irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1 | iex
   ```

   Linux 和 macOS：

   ```bash
   curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh
   ```

2. 启动。浏览器会自动打开，而且已经登录：

   ```bash
   harness serve
   ```

3. 打开`设置`，在`供应商与账户`里接入一个模型。

[开始使用](docs/zh-CN/getting-started.md)一步步带你完成第一个会话，也介绍手动安装、从源码构建、手机访问、更新和卸载。

## 通道

| 通道 | 需要什么 |
|---|---|
| Claude | 官方 Claude Code CLI，用你的订阅登录；或者一个 API 密钥 |
| ChatGPT | 一个 ChatGPT 账号 |
| AGY | 官方 AGY CLI，已登录 |
| API | Anthropic、OpenAI、DeepSeek 或兼容服务的密钥 |

[通道](docs/zh-CN/channels.md)说明怎么设置，以及每种通道能做什么。

## 安全

Minar 以你的权限在电脑上运行命令。审批能防止失误，但 Minar 不是隔离恶意代码的沙箱。在你允许局域网访问之前，它只在本机监听；任何时候都不要让它能从互联网访问。让其他设备连进来之前，请先读[安全](SECURITY.zh-CN.md)。

## 评测

我们让 Claude Code、Minar 和 Codex 做同样的长编码任务，思考强度都是 medium：

| 任务 | Claude Code，Opus 5.6 | Minar，Opus 5.6 | Minar 图片版，Opus 5.6 | Codex，GPT-6.3 Astra |
|---|---:|---:|---:|---:|
| TinyLedger，费用 | $14.93 | $13.77 | $8.67 | $38.85 |
| TinyLedger，得分 | 1.000 | 1.000 | 1.000 | 1.000 |
| 77 张工单，费用 | $16.00 | $13.63 | $11.58 | $8.43 |
| 77 张工单，得分 | 0.992 | 0.993 | 0.991 | 0.958 |
| RoadmapBench 公开题 5 道，平均费用 | $7.78 | — | $4.94 | — |
| RoadmapBench 公开题 5 道，平均得分 | 0.861 | — | 0.906 | — |

图片版是默认关闭的实验功能。有些数字只来自一轮，— 表示没有跑。

金额是每轮的估算费用，不是实际扣费。在 30 道短任务上，我们没有看到稳定的节省。TinyLedger 和工单都是我们自己出的，不要指望每个任务都有同样的差别。[评测结果](docs/zh-CN/benchmarks/README.md)列出了全部轮次、方法和原因。

## 更多

- [文档](docs/zh-CN/README.md)：全部页面，按你想做的事排列
- [参与贡献](CONTRIBUTING.zh-CN.md)：报告问题、提交改动
- [更新日志](CHANGELOG.zh-CN.md)
- [架构](docs/zh-CN/development/architecture.md)：程序是怎么搭起来的

程序叫 `harness`，它的文件夹和变量也用这个名字。`minar` 是同一个命令的另一个名字。

## 许可证

[MIT](LICENSE)
