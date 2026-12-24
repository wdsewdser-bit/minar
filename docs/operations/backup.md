# Backups

Everything Minar stores is in its home directory: `~/.harness`, on Windows `%USERPROFILE%\.harness`. A backup is a copy of three things in it.

| Topic | In short |
| --- | --- |
| [What belongs in a backup](#what-belongs-in-a-backup) | `data`, `config.json` and `auth.key` |
| [Make a backup](#make-a-backup) | Copy the folder while the server is stopped, or use a script while it runs |
| [Check a backup](#check-a-backup) | `harness backup verify` checks one session of a copy |
| [Restore](#restore) | Put the copy in place and start the same version or a newer one |
| [Copies made by a deployment](#copies-made-by-a-deployment) | The Windows deployment copies the database before it changes its structure |

## What belongs in a backup

| In the home directory | Content |
| --- | --- |
| `data` | The database with your sessions and settings, the stored file versions for undo, and your attachments |
| `config.json` | Settings that are read at the start |
| `auth.key` | The administrator key of this computer |

The folders `releases`, `backups`, `logs`, `bin` and `web-only` are not needed.

> A backup contains your conversations and file contents in readable form. Treat it like a password: do not attach it to an issue and do not put it into a
> repository.

Not part of a backup:

- **Your projects.** Minar stores the previous versions of files it has changed, but this is no copy of a project.
- **The ChatGPT sign-in.** It is in the credential store of Windows. Sign in again on another computer.
- **Working API keys for another computer.** Keys that you typed into the settings are encrypted for your Windows account. Enter them again elsewhere.
- **The sign-ins of Claude and AGY.** They belong to these programs.

## Make a backup

**With the server stopped.** Press Ctrl+C in the window of the server, or run `scripts\harness-service.ps1 stop` for a deployed one. Then copy the home
directory.

**While the server is running.** This needs a checkout of the repository and Node.js 24 or later. The destination must be a new folder:

```bash
node scripts/deploy-snapshot.mjs "$HOME/.harness" "<new folder>"
```

The script copies the database in one consistent state and checks the copy. After that it copies the other files. Do not delete sessions while it is
working.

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
5. On another computer, sign in and enter your API keys again.

## Copies made by a deployment

[`scripts/deploy.ps1`](deploy-windows.md) copies the database before a restart, but only if the new version changes the structure of the database. The copy
is in the backup directory under `backup-pre-…\pre-stop\data\database.sqlite`. It contains only the database, so it does not replace a backup.

The newest copy is kept and older ones are deleted. `-Keep` or `HARNESS_DEPLOY_KEEP_BACKUPS` changes the number. Two kinds of copies are never deleted:
those of an update that failed and was not resolved (they contain a file `RECOVERY_REQUIRED`), and the newest copy made before a change of the structure
(`PRE_MIGRATION`). [Recovery](recovery.md#manual-recovery) describes how to use such a copy.
