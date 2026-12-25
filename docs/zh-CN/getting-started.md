<!-- source: docs/getting-started.md 70fba5d8a623 -->

[English](../getting-started.md)

# 开始使用

Minar 是运行在你自己电脑上的编程助手。装好一个程序，启动它，接入模型，就可以在浏览器、终端或手机上用它干活。

网页界面是中文，终端界面和命令行是英文。

## 需要准备什么

| 用途 | 需要 |
|---|---|
| 运行 Minar | [Node.js](https://nodejs.org) 22.18 或更高版本，能用 `node` 启动 |
| 模型 | 一个 API 密钥、Claude 或 ChatGPT 订阅，或者 AGY CLI。见[通道](channels.md) |
| 内置浏览器工具 | Chrome、Edge 或 Chromium |
| 从源码构建 | Git、Rust 1.91 或更高版本，以及一个 C 编译器 |

各系统要装的软件包，以及哪些功能用不了，见[支持的系统](platforms.md)。

## 安装

安装脚本会下载适合你系统的最新版本，校验后装到你的用户下，不需要管理员权限。

Windows 上用 PowerShell：

```powershell
irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1 | iex
```

Linux 和 macOS：

```bash
curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh
```

装好后就有了命令 `harness`，`minar` 是它的另一个名字。

如果终端找不到这个命令，请开一个新终端。在 Linux 和 macOS 上，文件夹 `~/.local/bin` 必须在 `PATH` 里；不在的话，安装脚本会提醒你。用下面其中一行把它加进去，然后开一个新终端：

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zprofile    # macOS
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc      # 使用 bash 的 Linux
```

### 安装脚本的选项

| 用途 | Windows | Linux、macOS |
|---|---|---|
| 登录时启动 Minar | `-Startup` | `--service` |
| 安装指定版本 | `-Version 1.0.0` | `--version 1.0.0` |
| 安装已经下载好的安装包 | `-Archive <file>` | `--archive <file>` |
| 卸载 Minar | `-Uninstall` | `--uninstall` |

带选项时命令要稍长一点。例如，登录时启动 Minar：

```powershell
& ([scriptblock]::Create((irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1))) -Startup
```

```bash
curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh -s -- --service
```

这样启动的 Minar 不会打开浏览器：请自己打开 `http://127.0.0.1:8787` 并[登录](#登录网页)。文件放在哪里、服务在各系统上怎么工作，见[支持的系统](platforms.md)。

### 手动安装

1. 从[发布页](https://github.com/wdsewdser-bit/minar/releases)下载适合你系统的安装包。
2. 解压到你想要的文件夹。
3. 在这个文件夹里打开终端，运行 `./harness serve`，Windows 上运行 `.\harness serve`。

要用 Claude，需要装一次它的 SDK。安装脚本会替你装好；手动安装时，在解压出来的文件夹里运行：

```bash
npm --prefix bridge/claude ci --omit=dev
```

### 从源码构建

```bash
git clone https://github.com/wdsewdser-bit/minar.git
cd minar
npm --prefix web ci              # 网页界面
npm --prefix web run build
npm --prefix bridge/claude ci    # Claude SDK，只有用 Claude 才需要
cargo build --release --locked -p harness-cli
```

构建出来的程序是 `target/release/harness`，Windows 上是 `target\release\harness.exe`。不要删掉仓库：程序要用到里面构建好的网页、脚本运行器和桥接程序。

## 启动

```bash
harness serve
```

如果是手动安装或自己构建的，这里和其他命令里的 `harness` 都要换成程序的路径。

服务在 `http://127.0.0.1:8787` 上监听，只有这台电脑能访问；它会在浏览器里打开网页界面，并自动登录。在这个终端里按 Ctrl+C 停止服务。

喜欢用终端的话，在项目目录里直接运行 `harness`，不带参数。没有服务在运行时，它会在后台启动一个，关掉终端以后服务仍会继续运行。全部命令，以及[怎样停止这个服务](cli.md#停止后台的服务)，见[命令行](cli.md)。

Minar 的数据都在 `~/.harness`：配置、数据库、密钥和日志。想放到别处，设置 `HARNESS_HOME`。

### 登录网页

由 Minar 自己打开的网页会自动登录。换了浏览器，或者服务在后台运行时，网页会要求输入 `电脑主密钥或配对码`。把文件 `~/.harness/auth.key` 里的文字粘贴进去，点 `配对并连接`。每个浏览器只需要做一次。这个密钥有全部权限，不要给别人。它只在这台电脑上有效，其他设备请用[配对码](#在手机上使用)。

## 接入模型

打开 `设置`，选择 `供应商与账户`。

- **API 密钥**：选择 `添加原生 API 供应商`，填写名称、地址和协议。在 `密钥来源` 里直接输入密钥，或者填写保存它的环境变量名。直接输入的密钥，在 Windows 上存进凭据管理器，在 Linux 和 macOS 上存进只有你的用户能读的文件。
- **Claude**：安装官方 Claude Code CLI，并在那里登录。Minar 通过 Claude SDK 使用这个登录。
- **ChatGPT**：在同一页登录，或者运行 `harness chatgpt login`。
- **AGY**：安装官方 AGY CLI，并在那里登录。

然后打开 `模型与档位`，给 `low`、`med`、`high`、`xhigh` 四个档位各选一个模型。一个会话用一个档位，它的帮手可以用别的档位。什么时候用哪个，见[功能](features.md#档位)。

## 第一个会话

1. 选择 `新建会话`。
2. 在 `工作目录` 里选一个已知项目，或者输入路径。Minar 在这个目录里工作。
3. 点 `确认创建`，写下你要做的事。

遇到需要许可的操作，Minar 会先问你。输入框下面的标签决定问得多勤：

| 设置 | 含义 |
|---|---|
| `每次询问` | 每次都问。这是默认值 |
| `自动允许编辑` | 可以直接改文件，其他操作都要问 |
| `全部允许` | 什么都不问。只用于你信任的项目和模型 |

Minar 工作时你也可以写消息：`排队` 会等当前工具做完再送达，`插话` 会停下当前输出，立刻送达。

如果做错了，停止这一轮，回到以前的某条消息。你可以选择退对话、退文件或两者都退，并且会先看到预览。

## 在手机上使用

1. 用 `harness serve --lan` 启动服务。它还会在电脑的私有地址（例如 192.168.x.x）上监听。加上 `--save-lan`，它会记住这些地址，以后每次启动都在上面监听。
2. 在电脑上打开设置里的 `设备与配对`，选择 `生成配对码`。
3. 用手机扫描二维码。手机和电脑必须在同一个网络或 VPN 里。

如果路由器以后给电脑换了地址，请指定一次：`harness serve --lan-address 192.168.1.20 --save-lan`。

配对码只能用一次，两分钟内有效。之后手机可以读、写和审批；设置、账号和删除会话只能在电脑上做。配对过的设备可以在同一页移除。绝不要把互联网上的端口转发到 Minar，请先读[安全](../../SECURITY.zh-CN.md)。

## 更新

再运行一次安装脚本。它把新版本放在旧版本旁边，所以 Minar 可以一直开着。然后停止服务，再重新启动。用 `--service` 设置的服务会自己重启。

如果是手动解压或自己构建的：停止服务，解压新的安装包，或者运行 `git pull` 后重新构建，再启动服务。

新版本第一次启动时会更新数据库。如果数据库结构有变化，Minar 会先在 `~/.harness/data/backups` 里保存一份副本。旧版本打不开更新后的数据库，所以要退回旧版本，只能靠这份副本或你自己的[备份](operations/backup.md)。

## 卸载

1. 如果登录过 ChatGPT，运行 `harness chatgpt logout`。
2. 停止服务。
3. 运行安装脚本，加上 `-Uninstall` 或 `--uninstall`；或者删除你解压的文件夹。

设置和会话仍留在 `~/.harness`。不再需要的话，把这个文件夹也删掉。Windows 上保存的密钥在凭据管理器里：删除名称以 `harness.chatgpt.experimental` 结尾的条目。

你的项目不会被改动。
