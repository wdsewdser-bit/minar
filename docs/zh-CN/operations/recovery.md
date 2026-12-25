<!-- source: docs/operations/recovery.md ee55efe2d782 -->

[English](../../operations/recovery.md)

# 故障恢复

更新失败，或者服务起不来时怎么办。

> 在保存好现在的数据库之前，绝不要用旧数据库覆盖它。旧副本之后写入的一切，只在现在的数据库里才有。

| 情况 | 请看 |
| --- | --- |
| 服务起不来，或者没有回应 | [先看一看](#先看一看) |
| 部署脚本不肯开始 | [部署脚本的消息](#部署脚本的消息) |
| 热更新的结果不是 `switched` | [热更新的结果](#热更新的结果) |
| 服务一再崩溃 | [反复崩溃](#反复崩溃) |
| 脚本提示 `Manual recovery required` | [手动恢复](#手动恢复) |

## 先看一看

在这台电脑的浏览器里打开 `http://127.0.0.1:8787/healthz`。如果回答里有 `"ok":true`，说明服务在运行。否则看看它写了什么：

| 服务是怎样启动的 | 它的消息在哪里 |
| --- | --- |
| 在终端里运行 `harness serve`，或者用安装脚本在 Windows 上建的快捷方式 | 在服务的窗口里 |
| 在后台，由不带参数的 `harness` 或其他命令启动 | 主目录 `logs` 文件夹里的 `cli-serve.out` 和 `cli-serve.err` |
| 在 Linux 上作为服务运行 | `journalctl --user -u minar` |
| 在 macOS 上作为服务运行 | `~/Library/Logs/minar.log` |
| 用部署脚本启动 | 主目录 `logs` 文件夹里，文件名以端口和提交号开头 |

起不来的服务会写下一行以 `harness:` 开头的消息。常见的有：

| 这一行里有 | 原因和办法 |
| --- | --- |
| Windows 上的 `os error 10048`，Linux 上的 `os error 98`，macOS 上的 `os error 48` | 端口已经被占用，往往是另一个 Minar。结束那个程序，或者换一个端口：`harness serve --port 8790` |
| `config.json` | 这个文件里有错误，消息会指出位置。改正后再启动 |
| `unsupported migration version` | 这个数据库被更新的 Minar 版本改过。重新安装那个版本，或者使用[更新前的副本](backup.md#更新前做的副本) |

如果网页上只有 `Harness RPC v1`，说明网页界面还没有构建：见[从源码构建](../getting-started.md#从源码构建)。

对于部署的服务，这些命令能显示更多：

```powershell
.\scripts\harness-service.ps1 status
Invoke-RestMethod http://127.0.0.1:8787/healthz
Get-Content "$env:USERPROFILE\.harness\deploy-history.jsonl" -Tail 5
```

## 部署脚本的消息

| 消息 | 原因和办法 |
| --- | --- |
| `Deployment lock is held` | 另一次部署或清理正在进行。等它结束 |
| `Active work (…); deployment postponed` | 还有工作在运行。等一等，调高 `-IdleWaitSeconds`，或者用 `-Force` 中断工作 |
| `Listener does not match deploy state` 或 `is not an inspectable harness.exe` | 端口被别的程序占用，或者被你手动启动的服务占用。请自己停止它；脚本绝不会停止它不认识的进程 |
| `Already current` | 这个版本已经在运行。加上 `-Managed` 可以特意重启它 |
| `-Hot requires a running keeper` | 先用 `-Managed` 部署一次 |
| `Keeper has a hot deployment in progress` | 等它出结果。如果服务已经没有回应，用 `-Force` 接管 |
| `Incomplete release retained at …` | 之前有一次构建中断了。看一看那个文件夹，删掉它，再重新开始 |
| `Insufficient disk space … for pre-stop backup` | 复制数据库需要它 1.2 倍大小的空间。腾出空间，或者用 `HARNESS_DEPLOY_BACKUP_ROOT` 换一个磁盘 |
| `Health check timed out` | 新版本没有及时回应。数据库很大时，结构改变后的第一次启动可能要几分钟：调高 `-SmokeTimeoutSeconds` |

## 热更新的结果

| 结果 | 含义 | 怎么办 |
| --- | --- | --- |
| `switched` | 新版本在运行 | 什么都不用做 |
| `not_switched` | 旧版本继续运行。输出里写着原因 | 排除原因后再试，或者用普通更新 |
| `rolled_back` | 新版本接手了，但一直没有回应。keeper 结束了它，并启动上一个版本 | 查看新版本的日志 |
| `committed_unconfirmed` | 新版本接手了，但没有确认。keeper 不去动它，因为绝不能有两个服务同时写入 | 见下文 |
| `recovery_failed` | 两个版本都没能直接继续。keeper 确定没有别的服务还在运行时，会重新启动上一个版本 | 检查 `/healthz`。如果没有回应，用普通更新 |

遇到 `committed_unconfirmed` 时，先检查 `/healthz`。如果新版本有回应、工作正常，等正在运行的工作结束，再不带 `-Hot` 部署它一次。如果没有回应，加上 `-Force` 做普通更新。

## 反复崩溃

服务结束后，keeper 会重新启动它。如果一个版本连续失败三次，keeper 就改为启动在它之前运行的版本。启动后 20 秒内没有回应，也算失败。如果没有更早的版本，或者那个版本也失败，keeper 就不再尝试，你要重新部署。

`harness keeper status <endpoint>` 显示状态。endpoint 写在 `deploy-state-<port>.json` 的 `keeper` 里。`restart_fallback_reason` 说明为什么启动了更早的版本。

## 手动恢复

新版本失败，而上一个版本又打不开数据库时，脚本会停下，提示 `Manual recovery required`。到这一步还没有丢任何东西。

1. 不要启动任何程序，也不要删除任何文件。记下消息里的失败提交、上一个提交和备份文件夹。
2. 确认没有 `harness.exe` 还在运行。
3. 把整个主目录复制到安全的地方。`database.sqlite`、`database.sqlite-wal` 和 `database.sqlite-shm` 三个文件要放在一起。
4. 把更新前做的副本和现在的数据库作比较。这些命令只读取：

   ```powershell
   $before = '<backup folder>\pre-stop\data\database.sqlite'
   node scripts\deploy-db-check.mjs $before
   node scripts\deploy-rollback-schema.mjs $before "$env:USERPROFILE\.harness\data\database.sqlite"
   ```

   如果结构不同，第二个命令会以错误码结束。
5. **能前进就前进**：部署一个已经修好问题、又认识现在这个结构的版本。这样数据全都保留。
6. 只有在没有这样的版本时，才退回到副本。更新开始以后写入的一切都会丢失。把现在的三个数据库文件移出 `data` 文件夹，把 `pre-stop\data\database.sqlite` 复制进去，再运行 `.\scripts\harness-service.ps1 start`。失败的更新不会改变部署记录，所以启动的是更新之前运行的版本。
7. 检查最近的会话、它们的附件和你的账号。然后删除备份文件夹里的 `RECOVERY_REQUIRED` 文件。只要它还在，部署就不会删除这份备份。
