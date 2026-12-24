# Platforms

Minar runs on Windows, Linux and macOS. It is developed on Windows, where all tests run. Linux and macOS get less testing:
please [report](https://github.com/wdsewdser-bit/minar/issues) what does not work.

## What works where

| Feature | Windows | Linux | macOS |
|---|---|---|---|
| Server, web interface, terminal interface, command line | yes | yes | yes |
| API providers with the key in an environment variable | yes | yes | yes |
| API keys typed into the settings | yes | no | no |
| ChatGPT sign-in | yes | no | no |
| Claude through the SDK | yes | yes | yes |
| Claude through its interactive command line | yes | no | no |
| AGY command line | yes | yes | yes |
| AGY gateway, started by Minar | yes | no | no |
| Built-in browser tool | yes | yes | yes |
| Background services that outlive Minar | yes | yes | no |
| Deployment scripts and `harness ops` | yes | no | no |

Keys typed into the settings and the ChatGPT sign-in are stored with the encryption of your Windows account. Other systems have no
such store in Minar yet: put API keys into environment variables. See [Channels](channels.md).

## Windows

- **Running.** Install Node.js 22.18 or later. The interactive Claude channel also needs Python 3, reachable as `python.exe`.
- **Building.** Install the Visual Studio Build Tools with the workload "Desktop development with C++", and Rust with the default
  `x86_64-pc-windows-msvc` toolchain. The linker comes with Rust.
- **Commands.** The assistant runs commands in `cmd.exe` and can ask for PowerShell.
- **Browser tool.** Uses Edge or Chrome from the usual installation folders.
- **Start at sign-in.** Press Win+R, enter `shell:startup` and create a shortcut to `harness.exe serve --no-open` in that folder.
  [Deploying on Windows](operations/deploy-windows.md) describes a setup with rollback and updates without a restart.

## Linux

- **Running.** Install Node.js 22.18 or later. Many distributions ship an older version: use the packages from
  [nodejs.org](https://nodejs.org) or a version manager. Minimal images also need `bash` and `procps`.
- **Building.** Install Git, Rust and a C compiler. On Debian and Ubuntu:

```bash
sudo apt install git build-essential
```

- **Commands.** The assistant runs commands with `bash -lc`, so your login profile applies.
- **Browser tool.** Uses the first of `microsoft-edge`, `google-chrome` or `chromium` on `PATH`. Chromium from a snap package
  cannot open the profile folder of Minar: install Chrome, Edge or a regular package.
- **Phone access.** `--lan` finds one address: the one your default route uses. With a VPN or several network cards name the right one with
  `--lan-address`.
- **WSL 2.** Works like Linux. The virtual machine stops when nothing uses it, and Minar with it.

### Start with systemd

Save this as `~/.config/systemd/user/minar.service` and adjust the folder of Minar:

```ini
[Unit]
Description=Minar

[Service]
WorkingDirectory=%h/minar
ExecStart=%h/minar/harness serve --no-open
Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin
EnvironmentFile=-%h/.config/minar.env
KillSignal=SIGINT
KillMode=mixed
Restart=on-failure

[Install]
WantedBy=default.target
```

`PATH` must contain the folders of `node`, `claude` and your build tools. Put API keys into `~/.config/minar.env`, one `NAME=value` per line,
and protect the file:

```bash
chmod 600 ~/.config/minar.env
systemctl --user daemon-reload
systemctl --user enable --now minar
journalctl --user -u minar -f        # follow the log
loginctl enable-linger               # keep running after you log out
```

### Background services that outlive Minar

The assistant can start a development server that keeps running when Minar stops (`h.daemon_start` with `persist: true`,
see [Tools](tools.md)). On Linux this needs GNU coreutils: `/usr/bin/timeout --version` must start with `timeout (GNU coreutils)`.

- The service ends after one hour at the latest, also when Minar is not running. Stopping it or deleting its session ends it earlier.
- The command must stay in the foreground: no `&` at the end and no option that moves it to the background.
- Command line and output are stored as plain text in the data directory, readable only by you. Do not pass secrets.
- Minar keeps up to 64 such records per data directory.
- When Minar runs as a systemd service, stopping that service ends these processes too.

## macOS

- **Running.** Install Node.js 22.18 or later, for example with `brew install node`. If macOS refuses to open the downloaded program, remove
  the download mark: `xattr -dr com.apple.quarantine path/to/minar`.
- **Building.** Install the command line tools with `xcode-select --install`, and Rust.
- **Commands.** The assistant runs commands with `bash -lc`. Bash does not read the files of zsh: set `PATH` in `~/.bash_profile` too.
- **Browser tool.** Uses Edge, Chrome or Chromium from `/Applications`.
- **Phone access.** As on Linux, `--lan` finds one address. Use `--lan-address` for another one.

### Start with launchd

Save this as `~/Library/LaunchAgents/dev.minar.server.plist` and replace `/Users/YOU`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.minar.server</string>
  <key>WorkingDirectory</key><string>/Users/YOU/minar</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/YOU/minar/harness</string>
    <string>serve</string>
    <string>--no-open</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/minar.log</string>
</dict>
</plist>
```

```bash
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.minar.server.plist   # start
launchctl bootout gui/$(id -u)/dev.minar.server                                  # stop
```

API keys go into the `EnvironmentVariables` block. Make the file readable only for you with `chmod 600`.
