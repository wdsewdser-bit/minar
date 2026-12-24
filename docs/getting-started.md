# Getting started

Minar is a coding assistant that runs on your own computer. You install one program, start it, connect a model and
work with it in the browser, in the terminal or from your phone.

The web interface is in Chinese. This guide quotes its labels the way you see them, with the meaning next to them. The terminal
interface and the command line are in English.

## What you need

| For | You need |
|---|---|
| Running Minar | [Node.js](https://nodejs.org) 22.18 or later, reachable as `node` |
| A model | An API key, a Claude or ChatGPT subscription, or the AGY CLI. See [Channels](channels.md) |
| The built-in browser tool | Chrome, Edge or Chromium |
| Building from source | Git, Rust 1.91 or later and a C compiler |

[Platforms](platforms.md) lists the packages for each system and what does not work there.

## Install

### From a release archive

1. Download the archive for your system from the [releases page](https://github.com/wdsewdser-bit/minar/releases).
2. Unpack it into a folder of your choice.
3. Run `harness` (`harness.exe` on Windows) in that folder.

To use Claude, install its SDK once. Run this in the unpacked folder:

```bash
npm --prefix bridge/claude ci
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

The program is `target/release/harness` (`harness.exe` on Windows). Keep the repository: the program uses the web build, the script runner
and the bridges in it.

## Start

```bash
harness serve
```

The server listens on `http://127.0.0.1:8787`, reachable only from this computer, and opens the web interface in your browser. You are signed in
automatically. Press Ctrl+C in this terminal to stop the server.

If you prefer the terminal, run `harness` without arguments in your project directory. It starts the server in the background when none is
running. [Command line](cli.md) describes all commands.

Minar keeps its data in `~/.harness`: configuration, database, keys and logs. Set `HARNESS_HOME` to use another folder.

## Connect a model

Open the settings (`设置`) and choose `供应商与账户` (providers and accounts).

- **API key.** Choose `添加原生 API 供应商` (add an API provider): give it a name, the address and the protocol. Under `密钥来源`
  (source of the key) enter the key itself or the name of an environment variable that holds it. Keys you enter are encrypted for your
  Windows account. On Linux and macOS use an environment variable and set it before you start the server.
- **Claude.** Install the official Claude Code CLI and sign in there. Minar uses that sign-in through the Claude SDK.
- **ChatGPT.** Sign in on the same page, or run `harness chatgpt login`. Windows only.
- **AGY.** Install the official AGY CLI and sign in there.

Then open `模型与档位` (models and tiers) and choose a model for each of the four tiers `low`, `med`, `high` and `xhigh`. A session runs on one
tier, and helpers can use another one. [Features](features.md#tiers) explains when to use which.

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

You can write while Minar works: `排队` (queue) delivers your message after the current tool has finished, `插话` (interrupt) stops the current output
and delivers it at once.

If something went wrong, stop the turn and go back to an earlier message. You choose whether that affects the conversation, the files or both, and see
a preview first.

## Use it from your phone

1. Start the server with `harness serve --lan --save-lan`. It then also listens on the private addresses of your computer
   (such as 192.168.x.x), and remembers the choice.
2. On the computer open `设备与配对` (devices and pairing) in the settings and choose `生成配对码` (create a pairing code).
3. Scan the QR code with the phone. Phone and computer must be in the same network or VPN.

A code works once and only for two minutes. You can remove a paired device on the same page. Never forward a port from the internet to Minar:
read [Security](../SECURITY.md) first.

## Update

1. Stop the server.
2. Make a [backup](operations/backup.md).
3. Unpack the new archive, or run `git pull` and build again.
4. Start the server. It updates the database by itself.

An older version cannot open an updated database. To go back you need the backup.

## Uninstall

1. If you signed in to ChatGPT, run `harness chatgpt logout`. This removes the sign-in from the Windows credential store.
2. Stop the server and delete the program folder.
3. Delete `~/.harness`. This deletes all sessions.

Your projects are not touched.
