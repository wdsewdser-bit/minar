[简体中文](../zh-CN/operations/deploy-windows.md)

# Deploying on Windows

`scripts/deploy.ps1` builds one commit of this repository and runs it as a background service. It keeps the previous version, so you can go back, and it
can replace the running server while work is in progress.

You do not need it for normal use: [Getting started](../getting-started.md) is enough. It is meant for people who build Minar themselves and update it
often.

| Topic | In short |
| --- | --- |
| [Before you start](#before-you-start) | Git, Rust, Node.js and a commit hash |
| [First deployment](#first-deployment) | Look at the plan with `-DryRun`, then deploy with `-Managed` |
| [Update](#update) | `-Hot` without a restart, or a normal update with a restart |
| [Go back](#go-back) | `-Rollback` starts the previous version again |
| [Start, stop and status](#start-stop-and-status) | `harness-service.ps1` |
| [While developing](#while-developing) | `hot-dev.ps1` runs your uncommitted changes |
| [Options](#options) | All options of `deploy.ps1` |
| [Folders and records](#folders-and-records) | Where versions, logs and the history are |

If something goes wrong, see [Recovery](recovery.md).

## Before you start

- You need Windows PowerShell 5.1 or later, Git, Rust, and Node.js 24 or later.
- The scripts take a commit hash of 7 to 40 characters. `git rev-parse HEAD` prints the current one. Changes that are not committed are not deployed.
- The script warns when the drive of the build directory has less than 15 GB of free space.
- If Windows refuses to run scripts, start them like this: `powershell -ExecutionPolicy Bypass -File scripts\deploy.ps1 <commit>`

## First deployment

```powershell
.\scripts\deploy.ps1 <commit> -DryRun
.\scripts\deploy.ps1 <commit> -Managed
```

`-DryRun` prints the plan and changes nothing. `-Managed` starts the server under a small supervisor process, the keeper. The keeper restarts the server
after a crash and can later exchange it for a new version.

The script works in this order:

1. It builds the commit in a checkout of its own. A server that is already running stays up.
2. It waits up to 60 seconds until no work is running.
3. It copies the database if the new version changes the structure of the database. See [Backups](backup.md#copies-made-before-an-update).
4. It stops the old server and starts the new one.
5. It checks that the right version answers, that its log shows no errors, that sessions and settings can be read, and that Claude is ready.

If a step fails after the old server was stopped, the script starts the previous version again.

**Without Claude** the last check cannot pass. Add `-RequireClaudeReady:$false`.

## Update

| Command | What happens |
| --- | --- |
| `.\scripts\deploy.ps1 <commit> -Hot` | Hands running work over to the new version. Needs a service that was started with `-Managed` |
| `.\scripts\deploy.ps1 <commit>` | Stops the server and starts the new version. A managed service stays managed |
| `.\scripts\deploy.ps1 <commit> -WebOnly` | Builds and replaces only the web page of a managed service. The server keeps running |

- A hot update never changes the structure of the database. If the new version needs that, use the normal update.
- A hot update never falls back to a restart. If the work cannot be handed over, the old version goes on. The possible results are listed in
  [Recovery](recovery.md#results-of-a-hot-update).
- The normal update is put off if work is still running after the waiting time. The message names the jobs. `-Force` skips the wait and interrupts them.
- After `-WebOnly`, the next full deployment brings its own web page again.

To see which version is running:

```powershell
Invoke-RestMethod http://127.0.0.1:8787/healthz | Select-Object backend_commit,frontend_commit
```

## Go back

```powershell
.\scripts\deploy.ps1 <previous commit> -Rollback
```

This starts the previous version without building it again. You name the commit so that nothing happens by mistake: the script refuses any other commit
than the recorded previous one. Add `-StagedRollback` to go back to any version that is still in the release directory.

A managed version first checks, without changing anything, whether it can open the current database. If not, the script stops and the running server stays
up.

## Start, stop and status

```powershell
.\scripts\harness-service.ps1 status
.\scripts\harness-service.ps1 stop
.\scripts\harness-service.ps1 start
```

The script works with the version that was deployed last. The service does not start with Windows: run `start` after you have signed in. The messages of
this script are in Chinese.

## While developing

```powershell
.\scripts\hot-dev.ps1
.\scripts\hot-dev.ps1 -BuildWeb
```

`hot-dev.ps1` builds your working copy, including changes that are not committed, with a faster build profile and switches a managed service to it.

> The running server then uses the folders `bridge`, `runners`, `scripts`, `sidecars` and `web/dist` of your working copy directly. Do not move or delete
> them until you have deployed a commit with `deploy.ps1` again.

| Option | Effect |
| --- | --- |
| `-BuildWeb` | Also builds the web page. Without it, the page is built only if `web/dist` is missing |
| `-SkipWebBuild` | Never builds the web page |
| `-DryRun`, `-StageOnly` | Print the plan only; build without switching |
| `-RequireClaudeReady` | Also check that Claude is ready |
| `-SkipSmoke` | Skip the check after the switch |
| `-KeepDevReleases` | Number of development builds to keep, 5 by default |

## Options

| Option of `deploy.ps1` | Default | Effect |
| --- | --- | --- |
| `-Port` | 8787 | Port of the service |
| `-HarnessHome` | `%USERPROFILE%\.harness` | Home directory. A second instance needs its own port and its own home directory |
| `-ReleaseRoot` | `releases` in the home directory | Where the built versions are kept |
| `-TargetDir` | `.cargo-target` in the release directory | Build directory |
| `-LanAddress` | The addresses of the last deployment | Addresses for other devices in your network, separated by commas |
| `-IdleWaitSeconds` | 60 | How long to wait for running work, up to 3600 |
| `-SmokeTimeoutSeconds` | 90 | How long the new version may take to answer, 10 to 3600. Raise it for a large database |
| `-Keep` | 1 | Number of database copies to keep |
| `-SkipBackup` | off | Makes no copy of the database. You then cannot go back after a change of its structure |
| `-Force` | off | Does not wait for running work, and takes over a hot update that is stuck |
| `-StageOnly` | off | Builds the version without starting it |
| `-SkipCliInstall` | off | Does not copy `harness.exe` to `%USERPROFILE%\.harness\bin` and does not add this folder to your `PATH` |
| `-RequireClaudeReady` | on | Checks that Claude is ready |

`-Hot`, `-StageOnly` and `-WebOnly` cannot be combined with each other or with `-Managed`, `-Rollback` or `-Force`.

The directories can also be set with [environment variables](../configuration.md#deployment-on-windows).

## Folders and records

| Path | Content |
| --- | --- |
| `<release directory>\<first 12 characters of the commit>` | One built version. A deployment never deletes old versions; see [Storage](storage.md#old-versions) |
| `<home>\deploy-state-<port>.json` | The current and the previous version |
| `<home>\deploy-history.jsonl` | One line for each deployment with its result, for example `deploy-ok`, `hot-switched`, `rollback-ok` or `failed` |
| `<home>\logs` | Output of the server, in files that start with the port and the commit |
