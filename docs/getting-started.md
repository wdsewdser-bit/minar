[简体中文](zh-CN/getting-started.md)

# Getting started

Minar is a coding assistant that runs on your own computer. You install one program, start it, connect a model and work with it in the browser, in the
terminal or from your phone.

The web interface is in Chinese. This guide quotes its labels the way you see them, with the meaning next to them. The terminal interface and the command
line are in English.

## What you need

| For | You need |
|---|---|
| Running Minar | [Node.js](https://nodejs.org) 22.18 or later, reachable as `node` |
| A model | An API key, a Claude or ChatGPT subscription, or the AGY CLI. See [Channels](channels.md) |
| The built-in browser tool | Chrome, Edge or Chromium |
| Building from source | Git, Rust 1.91 or later and a C compiler |

[Platforms](platforms.md) lists the packages for each system and what does not work there.

## Install

The installer downloads the newest release for your system, checks it and installs it for your user. It needs no administrator rights.

Windows, in PowerShell:

```powershell
irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1 | iex
```

Linux and macOS:

```bash
curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh
```

You then have the command `harness`, with `minar` as a second name for it.

If the terminal does not find the command, open a new one. On Linux and macOS the folder `~/.local/bin` must be on your `PATH`; the installer tells you if
it is not. Add it with one of these lines, then open a new terminal:

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zprofile    # macOS
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc      # Linux with bash
```

### Options of the installer

| Purpose | Windows | Linux, macOS |
|---|---|---|
| Start Minar when you sign in | `-Startup` | `--service` |
| Install a certain version | `-Version 1.0.0` | `--version 1.0.0` |
| Install an archive that you have downloaded | `-Archive <file>` | `--archive <file>` |
| Remove Minar | `-Uninstall` | `--uninstall` |

Options need a slightly longer command. For example, to start Minar at sign-in:

```powershell
& ([scriptblock]::Create((irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1))) -Startup
```

```bash
curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh -s -- --service
```

Minar then starts without opening the browser: go to `http://127.0.0.1:8787` yourself and [sign in](#sign-in-to-the-page). [Platforms](platforms.md) says
where the files are and how the service works on each system.

### By hand

1. Download the archive for your system from the [releases page](https://github.com/wdsewdser-bit/minar/releases).
2. Unpack it into a folder of your choice.
3. Open a terminal in that folder and run `./harness serve`, on Windows `.\harness serve`.

To use Claude, install its SDK once. The installer does this for you; by hand run this in the unpacked folder:

```bash
npm --prefix bridge/claude ci --omit=dev
```

### From source

```bash
git clone https://github.com/wdsewdser-bit/minar.git
cd minar
npm --prefix web ci              # web interface
npm --prefix web run build
npm --prefix bridge/claude ci    # Claude SDK, only needed for Claude
cargo build --release --locked -p harness-cli
```

The program is `target/release/harness`, on Windows `target\release\harness.exe`. Keep the repository: the program uses the web build, the script runner
and the bridges in it.

## Start

```bash
harness serve
```

If you installed Minar by hand or built it yourself, write the path of the program in place of `harness`, here and in all other commands.

The server listens on `http://127.0.0.1:8787`, reachable only from this computer, and opens the web interface in your browser. You are signed in
automatically. Press Ctrl+C in this terminal to stop the server.

If you prefer the terminal, run `harness` without arguments in your project directory. When no server is running, this starts one in the background, and it
goes on after you close the terminal. [Command line](cli.md) describes all commands and [how to stop this server](cli.md#stop-a-server-in-the-background).

Minar keeps its data in `~/.harness`: configuration, database, keys and logs. Set `HARNESS_HOME` to use another folder.

### Sign in to the page

When Minar opens the page itself, you are signed in. In another browser, or when the server runs as a service, the page asks for `电脑主密钥或配对码` (main key of
the computer or pairing code). Paste the text from the file `~/.harness/auth.key` and choose `配对并连接` (connect). Each browser needs this once. Keep the key
to yourself: it has all rights. It works only on this computer; other devices use a [pairing code](#use-it-from-your-phone).

## Connect a model

Open the settings (`设置`) and choose `供应商与账户` (providers and accounts).

- **API key.** Choose `添加原生 API 供应商` (add an API provider): give it a name, the address and the protocol. Under `密钥来源` (source of the key) enter the key
  itself or the name of an environment variable that holds it. On Windows the credential manager keeps the keys that you enter, on Linux and macOS a file
  that only your user can read.
- **Claude.** Install the official Claude Code CLI and sign in there. Minar uses that sign-in through the Claude SDK.
- **ChatGPT.** Sign in on the same page, or run `harness chatgpt login`.
- **AGY.** Install the official AGY CLI and sign in there.

Then open `模型与档位` (models and tiers) and choose a model for each of the four tiers `low`, `med`, `high` and `xhigh`. A session runs on one tier, and
helpers can use another one. [Features](features.md#tiers) explains when to use which.

## Your first session

1. Choose `新建会话` (new session).
2. Under `工作目录` (working directory) pick a known project or type a path. Minar works inside this directory.
3. Confirm with `确认创建` and write what you want done.

Before an action that needs permission, Minar asks. The tag below the input box sets how often:

| Setting | Meaning |
|---|---|
| `每次询问` | Ask every time. The default |
| `自动允许编辑` | Allow file edits, ask for everything else |
| `全部允许` | Allow everything without asking. Use it only for projects and models you trust |

You can write while Minar works: `排队` (queue) delivers your message after the current tool has finished, `插话` (interrupt) stops the current output and
delivers it at once.

If something went wrong, stop the turn and go back to an earlier message. You choose whether that affects the conversation, the files or both, and see a
preview first.

## Use it from your phone

1. Start the server with `harness serve --lan`. It then also listens on the private addresses of your computer (such as 192.168.x.x). With `--save-lan` it
   remembers these addresses and listens on them at every start.
2. On the computer open `设备与配对` (devices and pairing) in the settings and choose `生成配对码` (create a pairing code).
3. Scan the QR code with the phone. Phone and computer must be in the same network or VPN.

If your router gives the computer another address later, name it once: `harness serve --lan-address 192.168.1.20 --save-lan`.

A code works once and only for two minutes. The phone can then read, write and approve; settings, accounts and the deletion of sessions stay with the
computer. You can remove a paired device on the same page. Never forward a port from the internet to Minar: read [Security](../SECURITY.md) first.

## Update

Run the installer again. It puts the new version beside the old one, so Minar can go on running meanwhile. Then stop the server and start it again. A
server that was set up with `--service` restarts by itself.

If you unpacked an archive by hand or built Minar yourself: stop the server, unpack the new archive or run `git pull` and build again, then start the
server.

The first start of a new version updates the database. If that changes its structure, Minar first saves a copy in `~/.harness/data/backups`. An older
version cannot open an updated database, so this copy or your own [backup](operations/backup.md) is the way back.

## Uninstall

1. If you signed in to ChatGPT, run `harness chatgpt logout`.
2. Stop the server.
3. Run the installer with `-Uninstall` or `--uninstall`, or delete the folder that you unpacked.

Your settings and sessions stay in `~/.harness`. Delete this folder too if you do not need them any more. On Windows, saved keys are in the credential
manager: delete the entries whose names end with `harness.chatgpt.experimental`.

Your projects are not touched.
