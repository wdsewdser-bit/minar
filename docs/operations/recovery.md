[简体中文](../zh-CN/operations/recovery.md)

# Recovery

What to do when an update fails or the server does not start.

> Never copy an older database over the current one before you have saved the current one. It contains everything that was written since.

| Situation | Read |
| --- | --- |
| The server does not start or does not answer | [Look first](#look-first) |
| A deployment refuses to start | [Messages of the deployment script](#messages-of-the-deployment-script) |
| A hot update did not end with `switched` | [Results of a hot update](#results-of-a-hot-update) |
| The server crashes again and again | [Crashes](#crashes) |
| The script says `Manual recovery required` | [Manual recovery](#manual-recovery) |

## Look first

Open `http://127.0.0.1:8787/healthz` in the browser of this computer. If the answer contains `"ok":true`, the server runs. Otherwise read what it has
written:

| How the server was started | Where its messages are |
| --- | --- |
| `harness serve` in a terminal, or the shortcut that the installer made on Windows | In the window of the server |
| In the background, by `harness` without arguments or by another command | `cli-serve.out` and `cli-serve.err` in the folder `logs` of the home directory |
| As a service on Linux | `journalctl --user -u minar` |
| As a service on macOS | `~/Library/Logs/minar.log` |
| With the deployment script | In the folder `logs` of the home directory, in files that start with the port and the commit |

A server that cannot start writes one line that begins with `harness:`. The usual ones:

| The line contains | Reason and remedy |
| --- | --- |
| `os error 10048` on Windows, `os error 98` on Linux, `os error 48` on macOS | The port is in use, often by another Minar. End that program, or choose another port: `harness serve --port 8790` |
| `config.json` | This file contains a mistake, and the message says where. Correct it and start again |
| `unsupported migration version` | A newer version of Minar has changed this database. Install that version again, or use the [copy from before the update](backup.md#copies-made-before-an-update) |

If the page shows only `Harness RPC v1`, the web interface has not been built: see [From source](../getting-started.md#from-source).

For a deployed service, these commands show more:

```powershell
.\scripts\harness-service.ps1 status
Invoke-RestMethod http://127.0.0.1:8787/healthz
Get-Content "$env:USERPROFILE\.harness\deploy-history.jsonl" -Tail 5
```

## Messages of the deployment script

| Message | Reason and remedy |
| --- | --- |
| `Deployment lock is held` | Another deployment or a clean-up is running. Wait for it |
| `Active work (…); deployment postponed` | Work is still running. Wait, raise `-IdleWaitSeconds`, or interrupt the work with `-Force` |
| `Listener does not match deploy state` or `is not an inspectable harness.exe` | The port is used by another program or by a server you started by hand. Stop it yourself; the script never stops a process it does not know |
| `Already current` | This version is running. `-Managed` restarts it on purpose |
| `-Hot requires a running keeper` | Deploy once with `-Managed` |
| `Keeper has a hot deployment in progress` | Wait for its result. If the server does not answer any more, `-Force` takes over |
| `Incomplete release retained at …` | An earlier build was interrupted. Look at the folder, delete it, and start again |
| `Insufficient disk space … for pre-stop backup` | The copy of the database needs 1.2 times its size. Free some space or choose another drive with `HARNESS_DEPLOY_BACKUP_ROOT` |
| `Health check timed out` | The new version did not answer in time. The first start after a change of the database structure can take minutes with a large database: raise `-SmokeTimeoutSeconds` |

## Results of a hot update

| Result | Meaning | What to do |
| --- | --- | --- |
| `switched` | The new version is running | Nothing |
| `not_switched` | The old version goes on. The output names the reason | Remove the reason and try again, or use the normal update |
| `rolled_back` | The new version took over but never answered. The keeper ended it and starts the previous version | Look into the log of the new version |
| `committed_unconfirmed` | The new version took over but did not confirm it. The keeper leaves it alone, because two servers must never write at the same time | See below |
| `recovery_failed` | Neither version could go on directly. The keeper starts the previous version again if it is sure that no other server is left | Check `/healthz`. If nothing answers, use the normal update |

After `committed_unconfirmed`, check `/healthz`. If the new version answers and works, let the running work finish and then deploy it once without `-Hot`.
If it does not answer, run the normal update with `-Force`.

## Crashes

The keeper restarts a server that has ended. If a version fails three times in a row, the keeper starts the version that ran before it. A version also
counts as failed if it does not answer within 20 seconds after its start. If there is no earlier version, or if that one fails too, the keeper stops trying
and you have to deploy again.

`harness keeper status <endpoint>` shows the state. The endpoint is in `deploy-state-<port>.json` under `keeper`. `restart_fallback_reason` says why an
earlier version was started.

## Manual recovery

The script stops with `Manual recovery required` when the new version failed and the previous version cannot open the database any more. Nothing is lost at
this point.

1. Do not start anything and do not delete any files. Write down the failed commit, the previous commit and the backup folder from the message.
2. Make sure that no `harness.exe` is running any more.
3. Copy the whole home directory to a safe place. The files `database.sqlite`, `database.sqlite-wal` and `database.sqlite-shm` belong together.
4. Compare the copy that was made before the update with the current database. These commands only read:

   ```powershell
   $before = '<backup folder>\pre-stop\data\database.sqlite'
   node scripts\deploy-db-check.mjs $before
   node scripts\deploy-rollback-schema.mjs $before "$env:USERPROFILE\.harness\data\database.sqlite"
   ```

   The second command ends with an error code if the structure differs.
5. **Go forward if you can.** Deploy a version that contains the fix and knows the current structure. This keeps all data.
6. Only if there is no such version, go back to the copy. You lose everything that was written after the update began. Move the three current database
   files out of the `data` folder, copy `pre-stop\data\database.sqlite` into it, and run `.\scripts\harness-service.ps1 start`. A failed update does not
   change the record, so this starts the version that ran before it.
7. Check the last sessions, their attachments and your accounts. Then delete the file `RECOVERY_REQUIRED` in the backup folder. While it exists, no
   deployment deletes this backup.
