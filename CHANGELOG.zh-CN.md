<!-- source: CHANGELOG.md 036dec9d2c61 -->

[English](CHANGELOG.md)

# 更新日志

这里列出 Minar 每个版本的变化，最新的在最前面。格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

## 未发布

### 变更

- ChatGPT：回答开始得更快，对话越长越明显。Minar 保持一条连接，只发新增的内容；回答也不再等思考摘要写完。

### 修复

- 模型写工具调用时偶尔会卡住，一直重复写同样的内容。现在 Minar 会很快截断，让模型重新发送这次调用；以前会一直写到输出上限，可能要等几十分钟。

## 1.0.0

首个公开版本。安装方法见[开始使用](https://github.com/wdsewdser-bit/minar/blob/main/docs/zh-CN/getting-started.md)。

### 新增

- 一个程序，支持 Windows、Linux 和 macOS，有网页界面、终端界面和命令行。安装脚本会下载适合你系统的安装包。
- 通过 Claude 和 ChatGPT 订阅、AGY 命令行，以及 Anthropic、OpenAI、DeepSeek 和兼容服务的 API 密钥使用模型。在每个通道上，助手用的工具都一样。从快到强分四个档位，每档还可以有一个备选模型。
- 长任务：有账本，新的上下文窗口会带着你的原话、进展和下一步开始。
- 处理文件、命令、后台服务、浏览器、图片和 MCP 服务的工具。助手可以把很多步放进一次调用。
- 子代理和团队，同时处理任务的不同部分。
- 回到以前的某条消息，退对话、退文件或两者都退；会话还可以分支。
- 按计划运行的自动化，每一轮的用量和估算费用，以及在订阅额度用完之前暂停。
- 操作前的审批，以及在你自己的网络里用配对码接入的手机。
- 会话备份的检查。Windows 上还有部署脚本，不用重启就能更新你自己构建的版本。

需要知道：网页界面有英文和中文，终端界面和命令行是英文。Minar 是为一个人做的，不是沙箱。让其他设备连进来之前，请先读[安全](https://github.com/wdsewdser-bit/minar/blob/main/SECURITY.zh-CN.md)。
