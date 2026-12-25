<!-- source: docs/operations/backup.md 4c797a830614 -->

[English](../../operations/backup.md)

# 备份

Minar 保存的东西都在它的主目录里：`~/.harness`，Windows 上是 `%USERPROFILE%\.harness`。备份就是把其中几样复制一份。

| 主题 | 一句话 |
| --- | --- |
| [备份里要有什么](#备份里要有什么) | `data`、`config.json`、`auth.key` 和各种登录 |
| [做备份](#做备份) | 停止服务后复制文件夹，或者在服务运行时用脚本 |
| [检查备份](#检查备份) | `harness backup verify` 检查副本里的一个会话 |
| [恢复](#恢复) | 把副本放回原处，启动同一个版本或更新的版本 |
| [更新前做的副本](#更新前做的副本) | Minar 改变数据库结构之前，会先复制数据库 |

## 备份里要有什么

| 主目录里的 | 内容 |
| --- | --- |
| `data` | 数据库（会话和设置）、用于撤销的旧文件版本，以及你的附件 |
| `config.json` | 启动时读取的设置 |
| `auth.key` | 这台电脑的管理员密钥 |
| `credentials` | 只有 Linux 和 macOS 有：你输入的 API 密钥和 ChatGPT 登录 |
| `agy-accounts` | 你在 Minar 里添加的 AGY 账号的登录 |

其他的都不需要：`releases`、`backups`、`logs`、`bin`、`web-only`，以及存着内置浏览器登录状态的 `browser-profile`。

> 备份里有你的对话、文件内容和登录信息，都没有加密。请像对待密码一样对待它：不要附在 issue 里，也不要放进代码仓库。

不在备份里的：

- **你的项目**：Minar 只保存它改过的文件的旧版本，这不是项目的副本。
- **Windows 上的 API 密钥和 ChatGPT 登录**：它们由 Windows 为你的用户账户保管。换一台电脑时，要重新输入。
- **Claude Code 和 AGY 这两个程序的登录**：它们属于这些程序。

## 做备份

**停止服务后**：在服务的窗口里按 Ctrl+C；如果是部署的服务，运行 `scripts\harness-service.ps1 stop`。然后复制主目录。

**服务运行时**：需要克隆好的仓库，以及 Node.js 24 或更高版本。目标必须是一个新文件夹：

```bash
node scripts/deploy/db.mjs snapshot "$HOME/.harness" "<new folder>"
```

脚本先复制数据库，保证副本处于同一时刻的完整状态，再检查副本。之后复制 `data` 里的其他文件、`config.json` 和 `auth.key`。如果不想重新登录，请自己复制 `credentials` 和 `agy-accounts`。脚本工作时不要删除会话。

## 检查备份

```bash
harness backup verify --snapshot-db "<backup>/data/database.sqlite" --session-id "<session id>"
```

`harness sessions` 会列出会话 ID。这个命令检查三件事：会话的记录有没有缺口，保存的内容和校验和是否一致，能不能用它重建上下文。它只读取，不需要服务，也不需要模型。结果是一个 JSON 对象，不含会话的内容：

| `status` | 退出码 | 含义 |
| --- | --- | --- |
| `verified` | 0 | 会话完整 |
| `partial` | 1 | 有内容缺失或损坏，或者副本来自另一个版本的 Minar，或者会话太大，没法这样检查 |
| `unreadable` | 1 | 副本打不开，或者里面没有这个会话 |

用法不对时，退出码是 2。

- 它只检查这一个会话，不说明其他会话、你的项目和各种登录的情况。
- 它不检查正在使用的数据库，也不检查旁边有 `-wal`、`-shm` 或 `-journal` 文件的副本。手动复制的文件夹里可能有这些文件，尤其是服务被强行结束时。这样的副本仍然可用。想检查的话，请用上面的脚本做副本。
- 上限：250,000 个事件，共 256 MiB；4,096 个检查点；保存的内容共 512 MiB，每个不超过 16 MiB。更大的会话会得到 `partial`。

## 恢复

1. 停止服务。
2. 给现在的主目录改个名字，留到一切正常为止。
3. 把备份复制到原来的位置。脚本做的备份本身就是完整的主目录。
4. 启动做备份时的 Minar 版本，或者更新的版本。更旧的版本打不开这个数据库。
5. 如果换了一台电脑，要重新登录，并输入备份里没有的 API 密钥。

## 更新前做的副本

如果新版本会改变数据库结构，Minar 会在它第一次启动时复制数据库，存为 `data/backups/before-update-of-schema-N.sqlite`，其中 N 是旧结构的编号。只保留最新的一份。要回到原来的版本：停止服务，把 `database.sqlite`、`database.sqlite-wal` 和 `database.sqlite-shm` 移出 `data` 文件夹，把副本放进去，改名为 `database.sqlite`，再启动旧版本。更新之后写入的内容，副本里没有。

这份副本只有数据库，所以不能代替备份。

[`scripts/deploy.ps1`](deploy-windows.md) 在停止旧服务之前还会再做一份副本，同样只在结构改变时才做。它放在备份目录里：`backup-pre-…\pre-stop\data\database.sqlite`。最新的一份会保留，更旧的会删除；保留多少份，用 `-Keep` 或 `HARNESS_DEPLOY_KEEP_BACKUPS` 改。有两种副本绝不会删除：更新失败后还没有处理完的（里面有 `RECOVERY_REQUIRED` 文件），以及最近一次结构改变之前做的（`PRE_MIGRATION`）。怎样使用这样的副本，见[故障恢复](recovery.md#手动恢复)。
