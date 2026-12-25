// Replaces a transcript with its stripped form. A backup is written first and comes back when a check fails.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { StripConcurrentWriteError, StripForbiddenError, StripVerificationError } from "./errors.mjs";
import { removeQuietly, replaceFile } from "./files.mjs";
import { withStripLock } from "./lock.mjs";
import { parseTranscriptJsonl, stripTailFromEntries } from "./plan.mjs";
import { verifyStrippedTranscript } from "./verify.mjs";

const MAX_BACKUPS = 3;

/**
 * `guard` is what the session is doing: nothing else may use the transcript. `beforeRenameHook` and `verifyHook` let a
 * test act between two steps.
 */
export function stripTailFile(filePath, options = {}) {
  const { guard, backupDir, fsOps = fs, protectedUuids = [], beforeRenameHook, verifyHook } = options;
  if (guard) assertNothingRuns(guard);
  if (!filePath || !fsOps.existsSync(filePath)) throw new Error(`Transcript file not found: ${filePath}`);

  return withStripLock(filePath, fsOps, () => {
    const original = readTranscript(filePath, fsOps);
    const plan = stripTailFromEntries(original.entries, { protectedUuids });
    let backupPath = null;
    if (plan.changed) {
      backupPath = writeBackup(filePath, original.text, { backupDir, fsOps });
      const text = plan.entries.map((entry) => original.lines.get(entry) ?? JSON.stringify(entry)).join("\n") + "\n";
      const job = { filePath, fsOps, original, plan, text, backupPath };
      const stamp = replaceTranscript(job, beforeRenameHook);
      try {
        verifyTranscript(job, stamp, verifyHook);
      } catch (error) {
        throw error instanceof StripConcurrentWriteError ? error : restoreTranscript(job, stamp, error);
      }
      removeOldBackups(backupPath, path.basename(filePath), fsOps);
    }
    const { changed, strippedBlocks, droppedEntries, lastRealUserIdx } = plan;
    return { changed, filePath, backupPath, strippedBlocks, droppedEntries, lastRealUserIdx, restored: false };
  });
}

function assertNothingRuns({ state, activeProcess, activeQuery, hasOpenTools }) {
  if (state === "Idle" && !activeProcess && !activeQuery && !hasOpenTools) return;
  const details = {
    state,
    activeProcess: Boolean(activeProcess),
    activeQuery: Boolean(activeQuery),
    hasOpenTools: Boolean(hasOpenTools),
  };
  throw new StripForbiddenError(
    `Refusing to strip transcript in state=${state} (activeProcess=${details.activeProcess}, activeQuery=${details.activeQuery}, hasOpenTools=${details.hasOpenTools})`,
    details,
  );
}

/** Time and size of the last write: another stamp means that somebody else has written to the file. */
const sameStamp = (a, b) => a.mtimeMs === b.mtimeMs && a.size === b.size;

function readTranscript(filePath, fsOps) {
  const stamp = fsOps.statSync(filePath);
  const text = fsOps.readFileSync(filePath, "utf8");
  const afterRead = fsOps.statSync(filePath);
  if (!sameStamp(stamp, afterRead)) {
    throw new StripConcurrentWriteError("Transcript changed while reading initial snapshot", {
      initialStat: stamp,
      afterReadStat: afterRead,
    });
  }
  const lines = new WeakMap(); // The entries that stay keep every byte of their line.
  return { stamp, text, lines, entries: parseTranscriptJsonl(text, lines) };
}

function writeBackup(filePath, text, { backupDir, fsOps }) {
  if (backupDir) fsOps.mkdirSync(backupDir, { recursive: true });
  const time = new Date().toISOString().replace(/[:.]/g, "-");
  const name = `${path.basename(filePath)}.bak-${time}-${crypto.randomBytes(3).toString("hex")}`;
  const backupPath = path.join(backupDir || path.dirname(filePath), name);
  fsOps.writeFileSync(backupPath, text, "utf8");
  return backupPath;
}

/** The names of the backups contain the time, so the oldest come first. */
function removeOldBackups(newest, transcriptName, fsOps) {
  const dir = path.dirname(newest);
  const backups = fsOps.readdirSync(dir).filter((name) => name.startsWith(`${transcriptName}.bak-`));
  for (const name of backups.sort().slice(0, -MAX_BACKUPS)) removeQuietly(path.join(dir, name), fsOps);
}

/** Returns the stamp of the new file. */
function replaceTranscript({ filePath, fsOps, original, text, backupPath }, beforeRenameHook) {
  const beforeRename = (tmpPath) => {
    beforeRenameHook?.({ filePath, tmpPath, backupPath });
    const now = fsOps.statSync(filePath);
    if (sameStamp(now, original.stamp)) return;
    const { mtimeMs, size } = original.stamp;
    throw new StripConcurrentWriteError(
      `Transcript modified concurrently before rename (mtime ${mtimeMs}->${now.mtimeMs}, size ${size}->${now.size})`,
      { initialStat: original.stamp, preRenameStat: now, backupPath },
    );
  };
  try {
    replaceFile(filePath, text, { fsOps, kind: "tmp", beforeRename });
    return fsOps.statSync(filePath);
  } catch (error) {
    // Nothing was replaced. If something was added meanwhile, the caller must know that the file is newer than the backup.
    if (error instanceof StripConcurrentWriteError || !isAppendedTo(original.text, filePath, fsOps)) throw error;
    throw new StripConcurrentWriteError(
      `Write error occurred alongside concurrent append; keeping disk file intact and preserving backup (${error.message})`,
      { backupPath, skippedRestoreDueToConcurrentAppend: true, cause: error.message },
    );
  }
}

function isAppendedTo(text, filePath, fsOps) {
  const now = fsOps.existsSync(filePath) ? fsOps.readFileSync(filePath, "utf8") : "";
  return now.length > text.length && now.startsWith(text);
}

function verifyTranscript({ filePath, fsOps, original, plan, text, backupPath }, stamp, verifyHook) {
  if (fsOps.readFileSync(filePath, "utf8") !== text) throw new Error("Transcript differs from the verified strip plan");
  const { entries: afterEntries, lastRealUserIdx, droppedUuids, preservedUuids } = plan;
  verifyStrippedTranscript({
    beforeEntries: original.entries,
    afterEntries,
    lastRealUserIdx,
    droppedUuids,
    preservedUuids,
  });
  verifyHook?.({ filePath, beforeEntries: original.entries, afterEntries, plan });
  const now = fsOps.statSync(filePath);
  if (!sameStamp(now, stamp)) {
    throw new StripConcurrentWriteError("Transcript modified concurrently during post-strip verification", {
      postRenameStat: stamp,
      endStat: now,
      backupPath,
    });
  }
}

/** Puts the backup back, unless somebody has written to the new file. Returns the error for the caller. */
function restoreTranscript({ filePath, fsOps, original, text, backupPath }, stamp, { message: reason }) {
  const writtenSince =
    (fsOps.existsSync(filePath) && !sameStamp(fsOps.statSync(filePath), stamp)) || isAppendedTo(text, filePath, fsOps);
  if (writtenSince) {
    return new StripVerificationError(
      `Post-strip verification failed (${reason}); skipped restore due to concurrent append, backup preserved at ${backupPath}`,
      { restored: false, skippedRestoreDueToConcurrentAppend: true, backupPath, reason },
    );
  }
  let restored = false;
  try {
    replaceFile(filePath, fsOps.readFileSync(backupPath, "utf8"), { fsOps, kind: "restore" });
    restored = fsOps.readFileSync(filePath, "utf8") === original.text;
  } catch {
    /* The backup is still there, and the error names it. */
  }
  return new StripVerificationError(`Post-strip verification failed (${reason}); restored=${restored}`, {
    restored,
    skippedRestoreDueToConcurrentAppend: false,
    backupPath,
    reason,
  });
}
