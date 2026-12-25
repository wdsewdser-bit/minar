[简体中文](zh-CN/platforms.md)

# Platforms

Minar runs on Windows, Linux and macOS. It is developed on Windows. The tests also run on Linux and macOS, but fewer people use it there: please
[report](https://github.com/wdsewdser-bit/minar/issues) what does not work.

## What works where

| Feature | Windows | Linux | macOS |
|---|---|---|---|
| Ready archives and the installer | x64 | x64, arm64 | x64, arm64 |
| Server, web interface, terminal interface, command line | yes | yes | yes |
| Saved API keys, ChatGPT sign-in | yes | yes | yes |
| Claude through the SDK, AGY command line | yes | yes | yes |
| Claude through its interactive command line | yes | no | no |
| Built-in browser tool | yes | yes | yes |
| Background services that outlive Minar | yes | yes | yes |
| AGY gateway | built from source | built from source | built from source |
| Deployment scripts and `harness ops` | yes | no | no |

## Where the installer puts things

| What | Windows | Linux, macOS |
|---|---|---|
| Program | `%LOCALAPPDATA%\Programs\Minar` | `~/.local/share/minar` |
| Commands `harness` and `minar` | the same folder, added to your `PATH` | `~/.local/bin` |
| Another folder for the program | environment variable `MINAR_INSTALL_DIR` | `MINAR_INSTALL_DIR`, for the commands `MINAR_BIN_DIR` |
| Your data | `%USERPROFILE%\.harness` | `~/.harness` |

An update puts the new version into a folder of its own and removes the old one as soon as no server uses it.

## Windows

- **Running.** Install Node.js 22.18 or later. The interactive Claude channel also needs Python 3, reachable as `python.exe`.
- **Building.** Install the Visual Studio Build Tools with the workload "Desktop development with C++", and Rust with the default `x86_64-pc-windows-msvc`
  toolchain. The linker comes with Rust.
- **Commands.** The assistant runs commands in `cmd.exe` and can ask for PowerShell.
- **Browser tool.** Uses Edge or Chrome from the usual installation folders.
- **Start at sign-in.** Run the installer with `-Startup`. It adds a shortcut to the Startup folder, which starts Minar in a minimized window. Close this
  window to stop Minar. The browser does not open: go to `http://127.0.0.1:8787` yourself. [Deploying on Windows](operations/deploy-windows.md) describes a
  setup with rollback and updates without a restart.

## Linux

- **Running.** Install Node.js 22.18 or later. Many distributions ship an older version: use the packages from [nodejs.org](https://nodejs.org) or a
  version manager. The archives need glibc 2.28 or later. On Alpine and other systems with musl, build Minar from source.
- **Building.** Install Git, Rust and a C compiler. On Debian and Ubuntu:

```bash
sudo apt install git build-essential
```

- **Commands.** The assistant runs commands with `bash -lc`, so your login profile applies. On a system without bash it uses `sh`.
- **Browser tool.** Uses the first of `microsoft-edge`, `google-chrome` or `chromium` on `PATH`. It skips a Chromium from a snap package, which cannot open
  the profile folder of Minar: install Chrome, Edge or a regular package. No browser starts for `root`: run the server as an ordinary user.
- **Phone access.** `--lan` uses every private address of the computer. `--lan-address` names a single one.
- **WSL 2.** Works like Linux. The virtual machine stops when nothing uses it, and Minar with it.

### Start with systemd

Run the installer with `--service`. It writes `~/.config/systemd/user/minar.service` and starts Minar at sign-in, and again after a crash or an update.

```bash
systemctl --user status minar        # does it run?
systemctl --user restart minar
journalctl --user -u minar -f        # follow the log
loginctl enable-linger               # keep running after you sign out
```

The service does not open a browser: go to `http://127.0.0.1:8787` yourself.

The service gets the `PATH` of the shell in which you ran the installer. If `node`, `claude` or a build tool moves later, run the installer again.

API keys that you keep in environment variables belong in `~/.config/minar.env`, one `NAME=value` per line. Protect the file with
`chmod 600 ~/.config/minar.env`.

If you built Minar from source, write the file yourself and adjust the folder:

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

Then run `systemctl --user daemon-reload` and `systemctl --user enable --now minar`.

## macOS

- **Running.** Install Node.js 22.18 or later, for example with `brew install node`. If macOS refuses to open a program that you downloaded in the browser,
  remove the download mark: `xattr -dr com.apple.quarantine path/to/minar`.
- **Building.** Install the command line tools with `xcode-select --install`, and Rust.
- **Commands.** The assistant runs commands with `bash -lc`. Bash does not read the files of zsh: set `PATH` in `~/.bash_profile` too.
- **Browser tool.** Uses Edge, Chrome or Chromium from `/Applications` or `~/Applications`.
- **Phone access.** As on Linux.

### Start with launchd

Run the installer with `--service`. It writes `~/Library/LaunchAgents/dev.minar.server.plist` and starts Minar at sign-in, and again after a crash or an
update. The log is `~/Library/Logs/minar.log`.

```bash
launchctl print gui/$(id -u)/dev.minar.server                                    # does it run?
launchctl bootout gui/$(id -u)/dev.minar.server                                  # stop
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.minar.server.plist   # start
```

The service does not open a browser: go to `http://127.0.0.1:8787` yourself.

The service gets the `PATH` of the shell in which you ran the installer. If `node`, `claude` or a build tool moves later, run the installer again.

API keys are best saved in the settings. If you prefer environment variables, add them to `EnvironmentVariables` in this file, and make it readable only
for you with `chmod 600`. An update writes the file again.

## Background services that outlive Minar

The assistant can start a development server that keeps running when Minar stops (`h.daemon_start` with `persist: true`, see [Tools](tools.md)).

- The service ends after one hour at the latest. On Linux and macOS this also happens when Minar is not running, on Windows as soon as Minar runs again.
- Stopping it or deleting its session ends it earlier.
- The command must stay in the foreground: no `&` at the end and no option that moves it to the background.
- Command line and output are stored as plain text in the data directory, readable only by you. Do not pass secrets.
- Minar keeps up to 64 such records per data directory.
- When Minar runs as a systemd service, stopping that service ends these processes too.
