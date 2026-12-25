// The lock file beside a transcript: only one bridge strips it at a time.

import path from "node:path";

export const STALE_ABANDONED_LOCK_MS = 30 * 60 * 1000;

function isDeadStripOwner(pid) {
  if (!Number.isSafeInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return false;
  } catch (err) {
    // A suspended process, PID reuse or unknown permissions are not proof of death.
    return err.code === "ESRCH";
  }
}

function isStaleMtime(targetPath, fsOps, thresholdMs) {
  try {
    const stat = fsOps.statSync(targetPath);
    return Number.isFinite(stat.mtimeMs) && Date.now() - stat.mtimeMs >= thresholdMs;
  } catch {
    return false;
  }
}

function tryReclaimStaleGuard(guardPath, fsOps, staleLockMs) {
  const ownerFile = path.join(guardPath, "owner.json");
  let canReclaim = false;
  try {
    const raw = fsOps.readFileSync(ownerFile, "utf8");
    const owner = JSON.parse(raw);
    if (isDeadStripOwner(owner?.pid)) {
      canReclaim = true;
    }
  } catch (err) {
    if (err?.code === "ENOENT" && isStaleMtime(guardPath, fsOps, staleLockMs)) {
      canReclaim = true;
    } else if (err?.code !== "ENOENT" && isStaleMtime(ownerFile, fsOps, staleLockMs)) {
      canReclaim = true;
    }
  }
  if (!canReclaim) return false;
  try {
    fsOps.unlinkSync(ownerFile);
  } catch {
    /* may not exist */
  }
  try {
    fsOps.rmdirSync(guardPath);
    return true;
  } catch {
    return false;
  }
}

export function openStripLock(lockPath, fsOps, staleLockMs = STALE_ABANDONED_LOCK_MS) {
  try {
    return fsOps.openSync(lockPath, "wx");
  } catch (busy) {
    if (busy.code !== "EEXIST") throw busy;

    // Only one reclaimer may inspect/remove a dead owner's lock. Read after
    // taking the guard, never steal a live lock on age alone, and always use
    // exclusive create in case a normal opener wins the gap.
    const guardPath = `${lockPath}.reclaim`;
    const ownerFile = path.join(guardPath, "owner.json");
    try {
      fsOps.mkdirSync(guardPath);
    } catch (guardErr) {
      if (guardErr?.code !== "EEXIST" || !tryReclaimStaleGuard(guardPath, fsOps, staleLockMs)) {
        throw busy;
      }
      fsOps.mkdirSync(guardPath);
    }
    try {
      try {
        fsOps.writeFileSync(ownerFile, JSON.stringify({ pid: process.pid, ts: Date.now() }));
      } catch {
        /* best-effort owner metadata */
      }
      const raw = fsOps.readFileSync(lockPath, "utf8");
      if (raw.length === 0) {
        // A 0-byte lock can result from a crash between open('wx') and metadata write.
        // Only reclaim if genuinely abandoned beyond staleLockMs and still 0-byte on recheck.
        if (!isStaleMtime(lockPath, fsOps, staleLockMs)) throw busy;
        if (fsOps.readFileSync(lockPath, "utf8") !== "") throw busy;
        fsOps.unlinkSync(lockPath);
        return fsOps.openSync(lockPath, "wx");
      }
      const holder = JSON.parse(raw);
      if (!isDeadStripOwner(holder?.pid)) throw busy;
      // The previous owner could have unlocked normally and exited during
      // the PID check. Revalidate its unique claim *after* confirming death.
      // A dead owner cannot release this claim and other reapers are fenced.
      if (fsOps.readFileSync(lockPath, "utf8") !== raw) throw busy;
      fsOps.unlinkSync(lockPath);
      return fsOps.openSync(lockPath, "wx");
    } finally {
      try {
        fsOps.unlinkSync(ownerFile);
      } catch {
        /* may not exist */
      }
      try {
        fsOps.rmdirSync(guardPath);
      } catch {
        /* fail closed */
      }
    }
  }
}
