// Replaces a transcript with its stripped form, with a backup, and restores it when a check fails.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { StripConcurrentWriteError, StripForbiddenError, StripVerificationError } from "./errors.mjs";
import { openStripLock, STALE_ABANDONED_LOCK_MS } from "./lock.mjs";
import { parseTranscriptJsonl, stripTailFromEntries } from "./plan.mjs";
import { verifyStrippedTranscript } from "./verify.mjs";

export const DEFAULT_MAX_BACKUPS = 3;

function rotateBackups(dir, baseName, maxBackups, fsOps) {
  if (!Number.isInteger(maxBackups) || maxBackups < 1) return [];
  const prefix = `${baseName}.bak-`;
  const candidates = fsOps
    .readdirSync(dir)
    .filter((f) => f.startsWith(prefix))
    .sort();
  const removed = [];
  while (candidates.length > maxBackups) {
    const oldest = candidates.shift();
    const oldestPath = path.join(dir, oldest);
    try {
      fsOps.unlinkSync(oldestPath);
      removed.push(oldestPath);
    } catch {
      /* ignore cleanup error */
    }
  }
  return removed;
}

function statEquals(a, b) {
  return Boolean(a && b && a.mtimeMs === b.mtimeMs && a.size === b.size);
}

export function stripTailFile(filePath, options = {}) {
  const {
    guard = null,
    backupDir = null,
    dryRun = false,
    fsOps = fs,
    verifyHook = null,
    beforeRenameHook = null,
    protectedUuids = [],
    maxBackups = DEFAULT_MAX_BACKUPS,
    staleLockMs = STALE_ABANDONED_LOCK_MS,
  } = options;

  if (guard) {
    const { state, activeProcess, activeQuery, hasOpenTools } = guard;
    if (state !== "Idle" || activeProcess || activeQuery || hasOpenTools) {
      throw new StripForbiddenError(
        `Refusing to strip transcript in state=${state} (activeProcess=${Boolean(activeProcess)}, activeQuery=${Boolean(activeQuery)}, hasOpenTools=${Boolean(hasOpenTools)})`,
        {
          state,
          activeProcess: Boolean(activeProcess),
          activeQuery: Boolean(activeQuery),
          hasOpenTools: Boolean(hasOpenTools),
        },
      );
    }
  }

  if (!filePath || !fsOps.existsSync(filePath)) {
    throw new Error(`Transcript file not found: ${filePath}`);
  }

  const targetDir = path.dirname(filePath);
  const baseName = path.basename(filePath);
  const lockPath = path.join(targetDir, `.${baseName}.strip.lock`);

  // 持有同目录排他锁文件（O_CREAT | O_EXCL），防止多个剥离动作并发交错。
  let fd;
  try {
    fd = openStripLock(lockPath, fsOps, staleLockMs);
    try {
      fsOps.writeFileSync(fd, JSON.stringify({ pid: process.pid, ts: Date.now(), id: crypto.randomUUID() }));
    } finally {
      fsOps.closeSync(fd);
    }
  } catch (lockErr) {
    if (fd !== undefined) {
      try {
        fsOps.unlinkSync(lockPath);
      } catch {
        /* best effort for our own incomplete lock */
      }
    }
    throw new StripConcurrentWriteError(`Failed to acquire transcript strip lock (${lockPath}): ${lockErr.message}`, {
      lockPath,
    });
  }

  try {
    const initialStat = fsOps.statSync(filePath);
    const originalRaw = fsOps.readFileSync(filePath, "utf8");
    const afterReadStat = fsOps.statSync(filePath);
    if (!statEquals(initialStat, afterReadStat)) {
      throw new StripConcurrentWriteError("Transcript changed while reading initial snapshot", {
        initialStat,
        afterReadStat,
      });
    }

    const sourceLines = new WeakMap();
    const beforeEntries = parseTranscriptJsonl(originalRaw, sourceLines);
    const plan = stripTailFromEntries(beforeEntries, { protectedUuids });

    if (!plan.changed) {
      return {
        changed: false,
        filePath,
        backupPath: null,
        strippedBlocks: 0,
        droppedEntries: 0,
        lastRealUserIdx: plan.lastRealUserIdx,
        restored: false,
      };
    }

    if (dryRun) {
      return {
        changed: true,
        dryRun: true,
        filePath,
        backupPath: null,
        strippedBlocks: plan.strippedBlocks,
        droppedEntries: plan.droppedEntries,
        lastRealUserIdx: plan.lastRealUserIdx,
        restored: false,
      };
    }

    // 1. 写前备份 / Pre-write backup
    const ts = new Date().toISOString().replace(/[:.]/g, "-");
    const suffix = `bak-${ts}-${crypto.randomBytes(3).toString("hex")}`;
    const actualBackupDir = backupDir || targetDir;
    if (backupDir) {
      fsOps.mkdirSync(backupDir, { recursive: true });
    }
    const backupPath = path.join(actualBackupDir, `${baseName}.${suffix}`);
    fsOps.writeFileSync(backupPath, originalRaw, "utf8");

    // 2. 写临时文件 -> rename 前复核 mtimeMs/size -> 原子 rename
    const newRaw = plan.entries.map((e) => sourceLines.get(e) ?? JSON.stringify(e)).join("\n") + "\n";
    const tmpPath = path.join(targetDir, `.${baseName}.tmp-${process.pid}-${crypto.randomBytes(4).toString("hex")}`);

    let postRenameStat = null;
    try {
      fsOps.writeFileSync(tmpPath, newRaw, "utf8");
      if (beforeRenameHook) {
        beforeRenameHook({ filePath, tmpPath, backupPath });
      }
      const preRenameStat = fsOps.statSync(filePath);
      if (!statEquals(preRenameStat, initialStat)) {
        throw new StripConcurrentWriteError(
          `Transcript modified concurrently before rename (mtime ${initialStat.mtimeMs}->${preRenameStat.mtimeMs}, size ${initialStat.size}->${preRenameStat.size})`,
          { initialStat, preRenameStat, backupPath },
        );
      }
      fsOps.renameSync(tmpPath, filePath);
      postRenameStat = fsOps.statSync(filePath);
    } catch (writeErr) {
      try {
        if (fsOps.existsSync(tmpPath)) fsOps.unlinkSync(tmpPath);
      } catch {
        /* ignore cleanup failure */
      }

      if (writeErr instanceof StripConcurrentWriteError) {
        throw writeErr;
      }

      // The transcript itself is only ever replaced by the rename. If something was appended meanwhile, the caller
      // must know that the file is newer than the backup.
      const diskNow = fsOps.existsSync(filePath) ? fsOps.readFileSync(filePath, "utf8") : null;
      const concurrentlyAppended =
        typeof diskNow === "string" && diskNow.length > originalRaw.length && diskNow.startsWith(originalRaw);
      if (concurrentlyAppended) {
        throw new StripConcurrentWriteError(
          `Write error occurred alongside concurrent append; keeping disk file intact and preserving backup (${writeErr.message})`,
          { backupPath, skippedRestoreDueToConcurrentAppend: true, cause: writeErr.message },
        );
      }
      throw writeErr;
    }

    // 3. 写后校验：失败时先确认未被并发追加再从备份还原；若已被并发追加，绝不覆盖，只抛错保留备份
    try {
      const writtenRaw = fsOps.readFileSync(filePath, "utf8");
      if (writtenRaw !== newRaw) throw new Error("Transcript differs from the verified strip plan");
      const afterEntries = plan.entries;
      verifyStrippedTranscript({
        beforeEntries,
        afterEntries,
        lastRealUserIdx: plan.lastRealUserIdx,
        droppedUuids: plan.droppedUuids,
        preservedUuids: plan.preservedUuids,
      });
      if (verifyHook) {
        verifyHook({ filePath, beforeEntries, afterEntries, plan });
      }
      // 校验结束再二次核对文件未被外部并发修改
      const endStat = fsOps.statSync(filePath);
      if (!statEquals(endStat, postRenameStat)) {
        throw new StripConcurrentWriteError("Transcript modified concurrently during post-strip verification", {
          postRenameStat,
          endStat,
          backupPath,
        });
      }
    } catch (verifyErr) {
      if (verifyErr instanceof StripConcurrentWriteError) {
        throw verifyErr;
      }

      // 检查自 postRenameStat 之后是否发生并发追加
      const nowStat = fsOps.existsSync(filePath) ? fsOps.statSync(filePath) : null;
      const nowRaw = fsOps.existsSync(filePath) ? fsOps.readFileSync(filePath, "utf8") : null;
      const concurrentAppendAfterRename =
        Boolean(nowStat && postRenameStat && !statEquals(nowStat, postRenameStat)) ||
        (typeof nowRaw === "string" && nowRaw.length > newRaw.length && nowRaw.startsWith(newRaw));

      if (concurrentAppendAfterRename) {
        throw new StripVerificationError(
          `Post-strip verification failed (${verifyErr.message}); skipped restore due to concurrent append, backup preserved at ${backupPath}`,
          {
            restored: false,
            skippedRestoreDueToConcurrentAppend: true,
            backupPath,
            reason: verifyErr.message,
          },
        );
      }

      let restored = false;
      const restoreTmp = path.join(
        targetDir,
        `.${baseName}.restore-${process.pid}-${crypto.randomBytes(4).toString("hex")}`,
      );
      try {
        const backupRaw = fsOps.readFileSync(backupPath, "utf8");
        fsOps.writeFileSync(restoreTmp, backupRaw, "utf8");
        fsOps.renameSync(restoreTmp, filePath);
        restored = fsOps.readFileSync(filePath, "utf8") === originalRaw;
      } catch {
        try {
          if (fsOps.existsSync(restoreTmp)) fsOps.unlinkSync(restoreTmp);
        } catch {
          /* ignore */
        }
        restored = false;
      }
      throw new StripVerificationError(`Post-strip verification failed (${verifyErr.message}); restored=${restored}`, {
        restored,
        skippedRestoreDueToConcurrentAppend: false,
        backupPath,
        reason: verifyErr.message,
      });
    }

    rotateBackups(actualBackupDir, baseName, maxBackups, fsOps);

    return {
      changed: true,
      filePath,
      backupPath,
      strippedBlocks: plan.strippedBlocks,
      droppedEntries: plan.droppedEntries,
      lastRealUserIdx: plan.lastRealUserIdx,
      restored: false,
    };
  } finally {
    try {
      fsOps.unlinkSync(lockPath);
    } catch {
      /* ignore unlock failure */
    }
  }
}
