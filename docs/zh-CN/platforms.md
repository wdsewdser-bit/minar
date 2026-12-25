<!-- source: docs/platforms.md b94bb867e209 -->

[English](../platforms.md)

# 支持的系统

Minar 能在 Windows、Linux 和 macOS 上运行。它在 Windows 上开发；测试也在 Linux 和 macOS 上运行，但在那里使用的人比较少，遇到问题请[告诉我们](https://github.com/wdsewdser-bit/minar/issues)。

## 各系统支持什么

| 功能 | Windows | Linux | macOS |
|---|---|---|---|
| 现成的安装包和安装脚本 | x64 | x64、arm64 | x64、arm64 |
| 服务、网页界面、终端界面、命令行 | 支持 | 支持 | 支持 |
| 保存 API 密钥、登录 ChatGPT | 支持 | 支持 | 支持 |
| Claude（通过 SDK）、AGY 命令行 | 支持 | 支持 | 支持 |
| Claude（通过它的交互式命令行） | 支持 | 不支持 | 不支持 |
| 内置浏览器工具 | 支持 | 支持 | 支持 |
| Minar 退出后仍在运行的后台服务 | 支持 | 支持 | 支持 |
| AGY 网关 | 从源码构建 | 从源码构建 | 从源码构建 |
| 部署脚本和 `harness ops` | 支持 | 不支持 | 不支持 |

## 安装脚本把东西放在哪里

| 内容 | Windows | Linux、macOS |
|---|---|---|
| 程序 | `%LOCALAPPDATA%\Programs\Minar` | `~/.local/share/minar` |
| 命令 `harness` 和 `minar` | 同一个文件夹，并加入 `PATH` | `~/.local/bin` |
| 把程序放到别的文件夹 | 环境变量 `MINAR_INSTALL_DIR` | `MINAR_INSTALL_DIR`，命令的位置用 `MINAR_BIN_DIR` |
| 你的数据 | `%USERPROFILE%\.harness` | `~/.harness` |

更新时，新版本放进单独的文件夹；旧版本等到没有服务在用时才删除。

## Windows

- **运行**：安装 Node.js 22.18 或更高版本。交互式 Claude 通道还需要 Python 3，而且能用 `python.exe` 启动。
- **构建**：安装 Visual Studio Build Tools，勾选“使用 C++ 的桌面开发”；再安装 Rust，用默认的 `x86_64-pc-windows-msvc` 工具链。链接器随 Rust 一起安装。
- **命令**：助手在 `cmd.exe` 里运行命令，需要时也可以用 PowerShell。
- **浏览器工具**：使用装在常规位置的 Edge 或 Chrome。
- **登录时启动**：运行安装脚本时加上 `-Startup`。它会在“启动”文件夹里放一个快捷方式，你登录系统后，Minar 在最小化的窗口里启动，关掉这个窗口就停止。它不会打开浏览器，请自己打开 `http://127.0.0.1:8787`。如果需要能回滚、不用重启就能更新的部署方式，见[在 Windows 上部署](operations/deploy-windows.md)。

## Linux

- **运行**：安装 Node.js 22.18 或更高版本。很多发行版自带的版本较旧，请用 [nodejs.org](https://nodejs.org) 的安装包或版本管理器。安装包需要 glibc 2.28 或更高版本。Alpine 等使用 musl 的系统，请从源码构建 Minar。
- **构建**：安装 Git、Rust 和 C 编译器。Debian 和 Ubuntu：

```bash
sudo apt install git build-essential
```

- **命令**：助手用 `bash -lc` 运行命令，所以你的登录配置会生效。没有 bash 的系统改用 `sh`。
- **浏览器工具**：依次在 `PATH` 里找 `microsoft-edge`、`google-chrome`、`chromium`，用找到的第一个。snap 包里的 Chromium 打不开 Minar 的配置文件夹，所以会被跳过：请安装 Chrome、Edge 或普通软件包。用 `root` 运行时浏览器启动不了：请用普通用户运行服务。
- **手机访问**：`--lan` 使用电脑的所有私有地址，`--lan-address` 只指定一个。
- **WSL 2**：和 Linux 一样。没有程序在用时，虚拟机会停止，Minar 也随之停止。

### 用 systemd 启动

运行安装脚本时加上 `--service`。它会写入 `~/.config/systemd/user/minar.service`，让 Minar 在你登录时启动，崩溃或更新后再次启动。

```bash
systemctl --user status minar        # 在运行吗？
systemctl --user restart minar
journalctl --user -u minar -f        # 跟踪日志
loginctl enable-linger               # 退出登录后继续运行
```

服务不会打开浏览器，请自己打开 `http://127.0.0.1:8787`。

服务使用你运行安装脚本时那个 shell 的 `PATH`。以后 `node`、`claude` 或某个构建工具换了位置，请重新运行安装脚本。

用环境变量保存的 API 密钥写进 `~/.config/minar.env`，每行一个 `NAME=value`。用 `chmod 600 ~/.config/minar.env` 保护这个文件。

如果是从源码构建的 Minar，请自己写这个文件，并改成你的文件夹：

```ini
[Unit]
Description=Minar

[Service]
ExecStart=%h/minar/target/release/harness serve --no-open
WorkingDirectory=%h
Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin
EnvironmentFile=-%h/.config/minar.env
Restart=on-failure
KillMode=mixed
TimeoutStopSec=30

[Install]
WantedBy=default.target
```

然后运行 `systemctl --user daemon-reload` 和 `systemctl --user enable --now minar`。

## macOS

- **运行**：安装 Node.js 22.18 或更高版本，例如用 `brew install node`。如果 macOS 不肯打开你在浏览器里下载的程序，去掉它的下载标记：`xattr -dr com.apple.quarantine path/to/minar`。
- **构建**：用 `xcode-select --install` 安装命令行工具，再安装 Rust。
- **命令**：助手用 `bash -lc` 运行命令。bash 不读 zsh 的配置文件，所以在 `~/.bash_profile` 里也要设置 `PATH`。
- **浏览器工具**：使用 `/Applications` 或 `~/Applications` 里的 Edge、Chrome 或 Chromium。
- **手机访问**：和 Linux 一样。

### 用 launchd 启动

运行安装脚本时加上 `--service`。它会写入 `~/Library/LaunchAgents/dev.minar.server.plist`，让 Minar 在你登录时启动，崩溃或更新后再次启动。日志在 `~/Library/Logs/minar.log`。

```bash
launchctl print gui/$(id -u)/dev.minar.server                                    # 在运行吗？
launchctl bootout gui/$(id -u)/dev.minar.server                                  # 停止
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.minar.server.plist   # 启动
```

服务不会打开浏览器，请自己打开 `http://127.0.0.1:8787`。

服务使用你运行安装脚本时那个 shell 的 `PATH`。以后 `node`、`claude` 或某个构建工具换了位置，请重新运行安装脚本。

API 密钥最好保存在设置里。想用环境变量的话，把它们加到这个文件的 `EnvironmentVariables` 里，并用 `chmod 600` 让文件只有你能读。更新时这个文件会被重写。

## Minar 退出后仍在运行的后台服务

助手可以启动一个开发服务，Minar 停止后它继续运行（`h.daemon_start` 加上 `persist: true`，见[工具](tools.md)）。

- 服务最多运行一小时。在 Linux 和 macOS 上，Minar 没在运行时也会按时结束；在 Windows 上，要等 Minar 再次运行时才结束。
- 停止服务或删除它的会话，它会提前结束。
- 命令必须留在前台：结尾不要加 `&`，也不要用让它转到后台的选项。
- 命令行和输出以明文保存在数据目录里，只有你能读。不要在里面传递密钥。
- 每个数据目录最多保留 64 条这样的记录。
- Minar 作为 systemd 服务运行时，停止这个服务也会结束这些进程。
