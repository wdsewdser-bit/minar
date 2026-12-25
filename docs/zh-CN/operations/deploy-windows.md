<!-- source: docs/operations/deploy-windows.md c4db39914cf9 -->

[English](../../operations/deploy-windows.md)

# 在 Windows 上部署

`scripts/deploy.ps1` 构建这个仓库的某个提交，把它作为后台服务运行。它会留着上一个版本，方便退回；还能在工作进行中替换正在运行的服务。

平时用不着它，看[开始使用](../getting-started.md)就够了。它适合自己构建 Minar、又经常更新的人。

| 主题 | 一句话 |
| --- | --- |
| [开始之前](#开始之前) | Git、Rust、Node.js 和一个提交号 |
| [第一次部署](#第一次部署) | 先用 `-DryRun` 看计划，再用 `-Managed` 部署 |
| [更新](#更新) | `-Hot` 不重启，普通更新会重启 |
| [退回](#退回) | `-Rollback` 重新启动上一个版本 |
| [启动、停止和状态](#启动停止和状态) | `harness-service.ps1` |
| [开发时](#开发时) | `hot-dev.ps1` 运行你还没提交的改动 |
| [选项](#选项) | `deploy.ps1` 的全部选项 |
| [文件夹和记录](#文件夹和记录) | 版本、日志和部署历史在哪里 |

如果出了问题，见[故障恢复](recovery.md)。

## 开始之前

- 需要 Windows PowerShell 5.1 或更高版本、Git、Rust，以及 Node.js 24 或更高版本。
- 脚本接受 7 到 40 个字符的提交号。`git rev-parse HEAD` 会输出当前的提交号。没有提交的改动不会被部署。
- 构建目录所在的磁盘剩余空间不到 15 GB 时，脚本会发出警告。
- 如果 Windows 拒绝运行脚本，请这样启动：`powershell -ExecutionPolicy Bypass -File scripts\deploy.ps1 <commit>`

## 第一次部署

```powershell
.\scripts\deploy.ps1 <commit> -DryRun
.\scripts\deploy.ps1 <commit> -Managed
```

`-DryRun` 只输出计划，什么都不改。`-Managed` 让服务由一个很小的看管进程（keeper）来启动。服务崩溃后，keeper 会重新启动它；以后还能把它换成新版本。

脚本按这个顺序工作：

1. 在单独的目录里检出并构建这个提交。已经在运行的服务不受影响。
2. 最多等 60 秒，直到没有工作在运行。
3. 如果新版本会改变数据库结构，先复制数据库。见[备份](backup.md#更新前做的副本)。
4. 停止旧服务，启动新服务。
5. 检查回应的版本对不对，日志里有没有错误，会话和设置能不能读取，Claude 是否就绪。

如果停止旧服务之后有哪一步失败，脚本会重新启动上一个版本。

**没有 Claude 时**，最后一项检查通不过。请加上 `-RequireClaudeReady:$false`。

## 更新

| 命令 | 结果 |
| --- | --- |
| `.\scripts\deploy.ps1 <commit> -Hot` | 把正在运行的工作交给新版本。服务必须是用 `-Managed` 启动的 |
| `.\scripts\deploy.ps1 <commit>` | 停止服务，启动新版本。原来由 keeper 看管的服务，以后也一样 |
| `.\scripts\deploy.ps1 <commit> -WebOnly` | 只构建并替换网页，服务继续运行。服务也必须由 keeper 看管 |

- 热更新绝不会改变数据库结构。如果新版本需要改变结构，请用普通更新。
- 热更新绝不会改成重启。如果工作交接不了，旧版本就继续运行。可能的结果列在[故障恢复](recovery.md#热更新的结果)里。
- 等待时间过后仍有工作在运行时，普通更新会推迟，消息里会写明是哪些工作。`-Force` 不等待，直接中断它们。
- 用过 `-WebOnly` 以后，下一次完整部署会换上它自己的网页。

查看正在运行的版本：

```powershell
Invoke-RestMethod http://127.0.0.1:8787/healthz | Select-Object backend_commit,frontend_commit
```

## 退回

```powershell
.\scripts\deploy.ps1 <previous commit> -Rollback
```

这会启动上一个版本，不用重新构建。要求写出提交号是为了避免误操作：只要不是记录里的上一个提交，脚本就会拒绝。加上 `-StagedRollback`，可以退回到版本目录里还有的任何一个版本。

由 keeper 看管的版本，会先检查自己能不能打开现在的数据库，这一步不改任何东西。如果打不开，脚本就停下，正在运行的服务不受影响。

## 启动、停止和状态

```powershell
.\scripts\harness-service.ps1 status
.\scripts\harness-service.ps1 stop
.\scripts\harness-service.ps1 start
```

这个脚本操作的是最后部署的版本。服务不会跟着 Windows 启动：登录以后运行 `start`。这个脚本输出的消息是中文。

## 开发时

```powershell
.\scripts\hot-dev.ps1
.\scripts\hot-dev.ps1 -BuildWeb
```

`hot-dev.ps1` 用更快的构建配置来构建你的工作目录，包括没有提交的改动，再让 keeper 看管的服务切换过去。

> 之后，正在运行的服务会直接使用你工作目录里的 `bridge`、`runners`、`scripts`、`sidecars` 和 `web/dist` 文件夹。在用 `deploy.ps1` 重新部署一个提交之前，不要移动或删除它们。

| 选项 | 作用 |
| --- | --- |
| `-BuildWeb` | 同时构建网页。不加时，只有缺少 `web/dist` 才会构建 |
| `-SkipWebBuild` | 从不构建网页 |
| `-DryRun`、`-StageOnly` | 前者只输出计划；后者只构建，不切换 |
| `-RequireClaudeReady` | 还要检查 Claude 是否就绪 |
| `-SkipSmoke` | 跳过切换后的检查 |
| `-KeepDevReleases` | 保留多少个开发版本，默认 5 个 |

## 选项

| `deploy.ps1` 的选项 | 默认值 | 作用 |
| --- | --- | --- |
| `-Port` | 8787 | 服务的端口 |
| `-HarnessHome` | `%USERPROFILE%\.harness` | 主目录。第二个实例要有自己的端口和自己的主目录 |
| `-ReleaseRoot` | 主目录里的 `releases` | 存放构建好的版本 |
| `-TargetDir` | 版本目录里的 `.cargo-target` | 构建目录 |
| `-LanAddress` | 上次部署用的地址 | 给同一网络里的其他设备用的地址，用逗号分隔 |
| `-IdleWaitSeconds` | 60 | 等正在运行的工作多少秒，最多 3600 |
| `-SmokeTimeoutSeconds` | 90 | 新版本最多用多少秒给出回应，10 到 3600。数据库很大时调高它 |
| `-Keep` | 1 | 保留多少份数据库副本 |
| `-SkipBackup` | 关 | 不复制数据库。这样一来，结构改变以后就退不回去了 |
| `-Force` | 关 | 不等正在运行的工作，并接管卡住的热更新 |
| `-StageOnly` | 关 | 只构建版本，不启动 |
| `-SkipCliInstall` | 关 | 不把 `harness.exe` 复制到 `%USERPROFILE%\.harness\bin`，也不把这个文件夹加进 `PATH` |
| `-RequireClaudeReady` | 开 | 检查 Claude 是否就绪 |

`-Hot`、`-StageOnly` 和 `-WebOnly` 不能互相组合，也不能和 `-Managed`、`-Rollback` 或 `-Force` 一起用。

这些目录也可以用[环境变量](../configuration.md#在-windows-上部署)设置。

## 文件夹和记录

| 路径 | 内容 |
| --- | --- |
| `<release directory>\<first 12 characters of the commit>` | 一个构建好的版本，在版本目录里，文件夹用提交号的开头命名。部署从不删除旧版本，见[存储空间](storage.md#旧版本) |
| `<home>\deploy-state-<port>.json` | 当前版本和上一个版本 |
| `<home>\deploy-history.jsonl` | 每次部署一行，写着结果，例如 `deploy-ok`、`hot-switched`、`rollback-ok` 或 `failed` |
| `<home>\logs` | 服务的输出，文件名以端口和提交号开头 |
