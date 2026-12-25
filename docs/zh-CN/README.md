<!-- source: docs/README.md 7b9e7b70c403 -->

[English](../README.md)

# 文档

第一次用 Minar？从[开始使用](getting-started.md)读起，它带你从安装走到第一个会话。

## 使用

| 页面 | 内容 |
|---|---|
| [开始使用](getting-started.md) | 安装、接入模型、第一个会话、手机、更新、卸载 |
| [功能](features.md) | 档位、审批、回退、子代理、自动化等 |
| [通道](channels.md) | 连接模型的几种方式：API 供应商、ChatGPT、Claude、AGY |
| [上下文](context.md) | 很长的对话怎样继续，哪些内容留在模型的记忆里 |
| [工具](tools.md) | 助手能在你的电脑上做什么，有哪些限制 |
| [命令行](cli.md) | 终端界面，以及 `harness` 的全部命令 |
| [配置](configuration.md) | 所有开关、`config.json`、环境变量 |
| [评测结果](benchmarks/README.md) | 与 Claude Code 比较费用和质量 |

## 运维

| 页面 | 内容 |
|---|---|
| [支持的系统](platforms.md) | Windows、Linux、macOS：哪些功能可用、要装的软件包、登录时启动 |
| [备份](operations/backup.md) | 要保存什么，怎样检查副本，怎样恢复 |
| [存储空间](operations/storage.md) | 什么占用磁盘，怎样腾出空间 |
| [故障恢复](operations/recovery.md) | 更新失败，或者服务起不来时怎么办 |
| [在 Windows 上部署](operations/deploy-windows.md) | 把自己构建的版本作为服务运行，不重启就能更新 |

[安全](../../SECURITY.zh-CN.md)说明 Minar 保护什么、不保护什么。

## 开发

| 页面 | 内容 |
|---|---|
| [开发](development/README.md) | 从哪里开始看代码 |
| [架构](development/architecture.md) | 有哪些程序和目录，一条消息怎样变成回答 |
| [测试](development/testing.md) | 检查改动要运行的命令 |
| [发布](development/releasing.md) | 一个版本是怎样做出来的 |
| [窗口设计](development/window-design.md) | 开启新上下文窗口的规则 |
| [Claude 桥接协议](development/claude-bridge-protocol.md) | 服务和 Claude 桥接程序之间的消息 |
| [评测工具](development/benchmarks-tools.md) | 测量费用和质量的脚本 |

[参与贡献](../../CONTRIBUTING.zh-CN.md)说明怎样报告问题、怎样提交改动。
