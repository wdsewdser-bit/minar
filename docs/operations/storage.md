[简体中文](../zh-CN/operations/storage.md)

# Storage

What Minar keeps on disk, what it deletes by itself, and how to free space.

| In the home directory | Content | When it is deleted |
| --- | --- | --- |
| `data/database.sqlite` | Sessions, messages and settings | With the session. The file itself does not shrink; see [Shrink the database](#shrink-the-database) |
| `data/blobs` | Larger contents, for example previous versions of files and long outputs | With the last session that uses them |
| `data/attachments` | Files you attached | With the session. Files that were never sent: after 24 hours |
| `data/backups` | The copy of the database from before the last update that changed its structure | When the next one is made. You can delete it once the new version works |
| `tmp/claude-transcripts` | Copies of Claude conversations from before [old thinking was removed](../development/claude-bridge-protocol.md#removing-old-thinking) | When the next turn of the conversation has worked. Copies left behind: after a week |
| `logs` | Output of the server | Never. Delete old files yourself |
| `releases`, `backups` | Only for the Windows deployment | See [Old versions](#old-versions) and [Backups](backup.md#copies-made-before-an-update) |

Texts in `data/blobs` are packed with gzip. After the update to version 1.0, Minar also packs the files that are there already, in the background and with
pauses, which can take an hour. Earlier versions cannot read packed files: to go back to one, use a copy of the data from before the update.

## Delete sessions

Open the menu `⋯` of a session in the sidebar and choose `删除…` (delete), then `永久删除` (delete permanently). This needs a device that may manage Minar.

It removes the messages of the session, its attachments, and the stored file versions that no other session uses. This cannot be undone, and you can no
longer revert the changes of this session. The files in your project stay as they are.

`归档` (archive) only moves a session out of the way. It frees no space.

## Shrink the database

The space of deleted sessions is used again for new ones, but the file keeps its size. To give the space back to the system, stop the server and run:

```bash
harness vacuum --data-dir "$HOME/.harness/data"
```

The command rewrites the database. While it runs it can need twice the size of the database.

## Old versions

This applies to the [Windows deployment](deploy-windows.md). Every deployed commit stays in the release directory until you delete it:

```powershell
harness ops list
harness ops clean --keep 3
harness ops clean --keep 3 --yes
```

The second command only shows what would be deleted. `--keep` is the number of newest versions that stay, 2 by default. The running version, the version
before it and everything the keeper still refers to are never deleted.

`.\scripts\disk-check.ps1` shows the free space, and with `-Report` also the size of the build, release and temporary directories.
`-Clean -WhatIf` shows what a larger clean-up would remove, and `-Clean` does it: temporary build data, old versions, and everything in the temporary
directory.

> `-Clean` empties the temporary directory completely. Never set `HARNESS_TMP_ROOT` to a folder that contains files you need.

## Copies of the database in the data folder

`data/before-w16d-r2-message-cleanup.sqlite` is a copy that Minar makes before it removes messages that were stored twice. It contains all sessions and is
not encrypted. Once you have seen that your sessions are complete, you can delete it. Files that end with `.sqlite.partial` are the rest of an interrupted
copy; delete them while no server is running.
