[简体中文](../zh-CN/operations/backup.md)

# Backups

Everything Minar stores is in its home directory: `~/.harness`, on Windows `%USERPROFILE%\.harness`. A backup is a copy of a few things in it.

| Topic | In short |
| --- | --- |
| [What belongs in a backup](#what-belongs-in-a-backup) | `data`, `config.json`, `auth.key` and the sign-ins |
| [Make a backup](#make-a-backup) | Copy the folder while the server is stopped, or use a script while it runs |
| [Check a backup](#check-a-backup) | `harness backup verify` checks one session of a copy |
| [Restore](#restore) | Put the copy in place and start the same version or a newer one |
| [Copies made before an update](#copies-made-before-an-update) | Minar copies the database before it changes its structure |

## What belongs in a backup

| In the home directory | Content |
| --- | --- |
| `data` | The database with your sessions and settings, the stored file versions for undo, and your attachments |
| `config.json` | Settings that are read at the start |
| `auth.key` | The administrator key of this computer |
| `credentials` | Linux and macOS only: the API keys you entered and the ChatGPT sign-in |
| `agy-accounts` | The sign-ins of the AGY accounts you added in Minar |

Everything else is not needed: `releases`, `backups`, `logs`, `bin`, `web-only`, and `browser-profile` with the logins of the built-in browser.

> A backup contains your conversations, file contents and sign-ins in readable form. Treat it like a password: do not attach it to an issue and do not put
> it into a repository.

Not part of a backup:

- **Your projects.** Minar stores the previous versions of files it has changed, but this is no copy of a project.
- **API keys and the ChatGPT sign-in on Windows.** Windows keeps them for your user account. On another computer, enter them again.
- **The sign-ins of the programs Claude Code and AGY.** They belong to these programs.

## Make a backup

**With the server stopped.** Press Ctrl+C in the window of the server, or run `scripts\harness-service.ps1 stop` for a deployed one. Then copy the home
directory.

**While the server is running.** This needs a checkout of the repository and Node.js 24 or later. The destination must be a new folder:

```bash
node scripts/deploy/db.mjs snapshot "$HOME/.harness" "<new folder>"
```

The script copies the database in one consistent state and checks the copy. After that it copies the other files in `data`, `config.json` and `auth.key`.
Copy `credentials` and `agy-accounts` yourself if you do not want to sign in again. Do not delete sessions while the script is working.

## Check a backup

```bash
harness backup verify --snapshot-db "<backup>/data/database.sqlite" --session-id "<session id>"
```

`harness sessions` lists the ids. The command checks whether the record of the session has gaps, whether the stored contents match their checksums, and
whether the context can be rebuilt from it. It only reads, and it needs neither a server nor a model. The result is one JSON object without any content of
the session:

| `status` | Exit code | Meaning |
| --- | --- | --- |
| `verified` | 0 | The session is complete |
| `partial` | 1 | Something is missing or damaged, the copy was made by a different version of Minar, or the session is too large for this check |
| `unreadable` | 1 | The copy cannot be opened or does not contain the session |

Wrong usage ends with exit code 2.

- The check covers this one session. It says nothing about other sessions, your projects or the sign-ins.
- It refuses the database that is in use, and a copy with a `-wal`, `-shm` or `-journal` file next to it. A folder that was copied by hand can contain such
  files, above all if the server was ended by force. The copy is still good. Use the script above if you want to check it.
- Limits: 250,000 events with 256 MiB in total, 4,096 checkpoints, and 512 MiB of stored contents with 16 MiB each. A larger session gives `partial`.

## Restore

1. Stop the server.
2. Rename the current home directory. Keep it until everything works.
3. Copy the backup to its place. A backup made by the script is a complete home directory.
4. Start the version of Minar that made the backup, or a newer one. An older version cannot open the database.
5. On another computer, sign in again and enter the API keys that were not part of the backup.

## Copies made before an update

When a new version changes the structure of the database, Minar copies the database at the first start: to `data/backups/before-update-of-schema-N.sqlite`,
where N is the number of the old structure. Only the newest of these copies is kept. To go back to the version you had, stop the server, move
`database.sqlite`, `database.sqlite-wal` and `database.sqlite-shm` out of the folder `data`, put the copy there as `database.sqlite`, and start the older
version. It does not have what was written since the update.

The copy contains only the database, so it does not replace a backup.

[`scripts/deploy.ps1`](deploy-windows.md) makes one more copy before it stops the old server, also only if the structure changes. It is in the backup
directory under `backup-pre-…\pre-stop\data\database.sqlite`. The newest copy is kept and older ones are deleted. `-Keep` or `HARNESS_DEPLOY_KEEP_BACKUPS`
changes the number. Two kinds of copies are never deleted: those of an update that failed and was not resolved (they contain a file `RECOVERY_REQUIRED`),
and the newest copy made before a change of the structure (`PRE_MIGRATION`). [Recovery](recovery.md#manual-recovery) describes how to use such a copy.
