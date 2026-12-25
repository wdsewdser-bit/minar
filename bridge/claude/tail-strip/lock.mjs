// The lock file beside a transcript: only one bridge strips it at a time.

import crypto from "node:crypto";
import path from "node:path";
import { hasEnded } from "../child-process.mjs";
import { StripConcurrentWriteError } from "./errors.mjs";
import { removeQuietly } from "./files.mjs";

/** Nobody is still about to write the owner into a lock file of this age. */
const ABANDONED_MS = 30 * 60_000;

export function withStripLock(filePath, fsOps, action) {
  const lockPath = path.join(path.dirname(filePath), `.${path.basename(filePath)}.strip.lock`);
  takeLock(lockPath, fsOps);
  try {
    return action();
  } finally {
    removeQuietly(lockPath, fsOps);
  }
}

function takeLock(lockPath, fsOps) {
  let fd;
  try {
    fd = openLock(lockPath, fsOps);
    try {
      fsOps.writeFileSync(fd, JSON.stringify({ pid: process.pid, ts: Date.now(), id: crypto.randomUUID() }));
    } finally {
      fsOps.closeSync(fd);
    }
  } catch (error) {
    if (fd !== undefined) removeQuietly(lockPath, fsOps); // our own, without an owner
    throw new StripConcurrentWriteError(`Failed to acquire transcript strip lock (${lockPath}): ${error.message}`, {
      lockPath,
    });
  }
}

function openLock(lockPath, fsOps) {
  try {
    return fsOps.openSync(lockPath, "wx");
  } catch (busy) {
    if (busy.code !== "EEXIST") throw busy;
    return withReclaimGuard(`${lockPath}.reclaim`, fsOps, busy, () => {
      if (!isAbandoned(lockPath, fsOps)) throw busy;
      fsOps.unlinkSync(lockPath);
      // "wx" again: another bridge may take the lock in this gap.
      return fsOps.openSync(lockPath, "wx");
    });
  }
}

/** Age proves nothing about a lock that names its owner: the owner has to be dead. */
function isAbandoned(lockPath, fsOps) {
  const lock = fsOps.readFileSync(lockPath, "utf8");
  // It is empty when its owner died between creating the file and writing to it.
  const abandoned = lock ? hasEnded(JSON.parse(lock)?.pid) : isOld(lockPath, fsOps);
  // The owner may have released it and ended after we read it, and another bridge may have taken it since then. A dead
  // owner cannot do that, and the guard keeps away all others: with the same text it is still the same lock.
  return abandoned && fsOps.readFileSync(lockPath, "utf8") === lock;
}

/** Only the process that creates this directory may look at the lock of another process and remove it. */
function withReclaimGuard(guardPath, fsOps, busy, action) {
  const ownerFile = path.join(guardPath, "owner.json");
  try {
    fsOps.mkdirSync(guardPath);
  } catch (error) {
    if (error?.code !== "EEXIST" || !removeAbandonedGuard(guardPath, ownerFile, fsOps)) throw busy;
    fsOps.mkdirSync(guardPath);
  }
  try {
    try {
      fsOps.writeFileSync(ownerFile, JSON.stringify({ pid: process.pid, ts: Date.now() }));
    } catch {
      /* A guard without an owner is removed by its age. */
    }
    return action();
  } finally {
    removeGuard(guardPath, ownerFile, fsOps);
  }
}

function removeAbandonedGuard(guardPath, ownerFile, fsOps) {
  let abandoned;
  try {
    abandoned = hasEnded(JSON.parse(fsOps.readFileSync(ownerFile, "utf8"))?.pid);
  } catch (error) {
    abandoned = isOld(error?.code === "ENOENT" ? guardPath : ownerFile, fsOps);
  }
  return abandoned && removeGuard(guardPath, ownerFile, fsOps);
}

function removeGuard(guardPath, ownerFile, fsOps) {
  removeQuietly(ownerFile, fsOps);
  try {
    fsOps.rmdirSync(guardPath);
    return true;
  } catch {
    return false;
  }
}

function isOld(file, fsOps) {
  try {
    return Date.now() - fsOps.statSync(file).mtimeMs >= ABANDONED_MS;
  } catch {
    return false;
  }
}
