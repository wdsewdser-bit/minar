<!-- source: docs/operations/storage.md c0dbdccbce11 -->

[English](../../operations/storage.md)

# 存储空间

Minar 在磁盘上保存什么，哪些会自己删除，怎样腾出空间。

| 主目录里的 | 内容 | 什么时候删除 |
| --- | --- | --- |
| `data/database.sqlite` | 会话、消息和设置 | 随会话删除。文件本身不会变小，见[压缩数据库](#压缩数据库) |
| `data/blobs` | 较大的内容，例如文件的旧版本和很长的输出 | 最后一个用到它的会话删除时 |
| `data/attachments` | 你附加的文件 | 随会话删除。没有发送出去的文件：24 小时后 |
| `data/backups` | 上一次改变数据库结构的更新之前，留下的数据库副本 | 做下一份时。确认新版本工作正常后，你可以删掉它 |
| `tmp/claude-transcripts` | [移除旧的思考内容](../development/claude-bridge-protocol.md#移除旧的思考内容)之前，留下的 Claude 对话副本 | 对话的下一轮正常完成时。遗留的副本：一周后 |
| `logs` | 服务的输出 | 从不。旧文件请自己删除 |
| `releases`、`backups` | 只有 Windows 部署才有 | 见[旧版本](#旧版本)和[备份](backup.md#更新前做的副本) |

`data/blobs` 里的文字用 gzip 压缩。更新到 1.0 版以后，Minar 还会在后台压缩已有的文件，一边压缩一边停顿，可能要一小时。更早的版本读不了压缩过的文件：想退回到那样的版本，请用更新之前的数据副本。

## 删除会话

在侧边栏打开会话的 `⋯` 菜单，选择 `删除…`，再点 `永久删除`。只有能管理 Minar 的设备才能这样做。

它会删除会话的消息、附件，以及没有其他会话在用的旧文件版本。删除后无法恢复，也不能再撤销这个会话做过的改动。项目里的文件保持原样。

`归档` 只是把会话收起来，不会腾出空间。

## 压缩数据库

删掉会话后空出来的地方会留给新会话用，但文件大小不变。要把空间还给系统，停止服务，然后运行：

```bash
harness vacuum --data-dir "$HOME/.harness/data"
```

这个命令会重写数据库。运行期间，它可能需要数据库两倍大小的空间。

## 旧版本

这一节只针对[在 Windows 上部署](deploy-windows.md)的服务。每个部署过的提交都留在版本目录里，直到你删除它：

```powershell
harness ops list
harness ops clean --keep 3
harness ops clean --keep 3 --yes
```

第二个命令只显示会删除什么。`--keep` 是保留多少个最新的版本，默认 2 个。正在运行的版本、它之前的版本，以及 keeper 还在用的一切，绝不会被删除。

`.\scripts\disk-check.ps1` 显示剩余空间，加上 `-Report` 还显示构建目录、版本目录和临时目录的大小。`-Clean -WhatIf` 显示更彻底的清理会删除什么，`-Clean` 才真的执行：临时的构建数据、旧版本，以及临时目录里的所有东西。

> `-Clean` 会把临时目录完全清空。绝不要把 `HARNESS_TMP_ROOT` 设成放着有用文件的文件夹。

## 数据文件夹里的数据库副本

`data/before-w16d-r2-message-cleanup.sqlite` 是 Minar 清理重复保存的消息之前做的副本。它包含所有会话，没有加密。确认会话都完整以后，就可以删掉它。以 `.sqlite.partial` 结尾的文件是复制中断后留下的，请在没有服务运行时删除它们。
