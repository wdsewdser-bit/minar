// 安全尾部思考块剥离器：仅在 Idle 边界执行；同目录锁文件互斥、二次 stat 校验、安全还原检查与备份轮转。
// Safe tail thinking stripper: Idle-only; same-dir lockfile mutex, double stat check, safe restore guard, backup rotation.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

export const DEFAULT_MAX_BACKUPS = 3;

export class StripForbiddenError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "StripForbiddenError";
    this.code = "STRIP_FORBIDDEN_IN_STATE";
    this.details = details;
  }
}

export class StripVerificationError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "StripVerificationError";
    this.code = "TAIL_STRIP_VERIFICATION_FAILED";
    this.details = details;
  }
}

export class StripConcurrentWriteError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = "StripConcurrentWriteError";
    this.code = "CONCURRENT_TRANSCRIPT_MODIFICATION";
    this.details = details;
  }
}

export function isRealUserEntry(entry) {
  if (!entry || entry.type !== "user" || entry.isMeta === true || entry.toolUseResult !== undefined || !entry.message) {
    return false;
  }
  const content = entry.message.content;
  if (typeof content === "string") {
    return content.length > 0;
  }
  if (Array.isArray(content)) {
    if (content.length === 0) return false;
    if (content.some((c) => c && c.type === "tool_result")) {
      return false;
    }
    return content.some((c) => c && typeof c.type === "string" && !isThinkingBlock(c));
  }
  return false;
}

export function parseTranscriptJsonl(rawText, sourceLines) {
  if (typeof rawText !== "string") {
    throw new Error("Transcript content must be a string");
  }
  const lines = rawText.split(/\r?\n/).filter((l) => l.trim().length > 0);
  return lines.map((line, idx) => {
    try {
      const obj = JSON.parse(line);
      if (!obj || typeof obj !== "object" || Array.isArray(obj)) {
        throw new Error("Entry must be a JSON object");
      }
      sourceLines?.set(obj, line);
      return obj;
    } catch (err) {
      throw new Error(`Invalid JSON at transcript line ${idx + 1}: ${err.message}`);
    }
  });
}

function isThinkingBlock(block) {
  return block && (block.type === "thinking" || block.type === "redacted_thinking");
}

export function findUnclosedTailTools(entries, lastRealUserIdx) {
  const openTools = new Set();
  for (let i = lastRealUserIdx + 1; i < entries.length; i++) {
    const e = entries[i];
    if (e.type === "assistant" && Array.isArray(e.message?.content)) {
      for (const c of e.message.content) {
        if (c?.type === "tool_use" && c.id) {
          openTools.add(c.id);
        }
      }
    } else if (e.type === "user" && Array.isArray(e.message?.content)) {
      for (const c of e.message.content) {
        if (c?.type === "tool_result" && c.tool_use_id) {
          openTools.delete(c.tool_use_id);
        }
      }
    }
  }
  return [...openTools];
}

export function stripTailFromEntries(entries, options = {}) {
  const { protectedUuids = [] } = options;
  const protectedSet = new Set((protectedUuids || []).filter(Boolean));
  // Only assistant content and parent links can change; never mutate the input.
  const cloned = entries.slice();

  let lastRealUserIdx = -1;
  for (let i = 0; i < cloned.length; i++) {
    if (isRealUserEntry(cloned[i])) {
      lastRealUserIdx = i;
    }
  }

  if (lastRealUserIdx < 0) {
    return {
      changed: false,
      lastRealUserIdx,
      strippedBlocks: 0,
      droppedEntries: 0,
      droppedUuids: new Map(),
      preservedUuids: new Set(),
      entries: cloned,
    };
  }

  const unclosedTools = findUnclosedTailTools(cloned, lastRealUserIdx);
  if (unclosedTools.length > 0) {
    throw new StripForbiddenError(
      `Refusing to strip transcript containing unclosed tool_use in tail: ${unclosedTools.join(", ")}`,
      { unclosedTools },
    );
  }

  let lastAssistantIdx = -1;
  for (let i = cloned.length - 1; i > lastRealUserIdx; i--) {
    if (cloned[i]?.type === "assistant") {
      lastAssistantIdx = i;
      break;
    }
  }

  let strippedBlocks = 0;
  const droppedUuids = new Map();
  const preservedUuids = new Set();
  const out = [];

  for (let i = 0; i < cloned.length; i++) {
    let entry = cloned[i];
    if (i > lastRealUserIdx && entry.type === "assistant" && Array.isArray(entry.message?.content)) {
      const nonThinking = entry.message.content.filter((c) => !isThinkingBlock(c));
      const hasThinking = nonThinking.length < entry.message.content.length;

      if (hasThinking) {
        const wouldEmpty = nonThinking.length === 0;
        const isProtected = Boolean(entry.uuid && protectedSet.has(entry.uuid));
        const isTerminalAssistantTip = i === lastAssistantIdx && wouldEmpty;

        if (wouldEmpty && (isProtected || isTerminalAssistantTip)) {
          if (entry.uuid) preservedUuids.add(entry.uuid);
          out.push(entry);
          continue;
        }

        strippedBlocks += entry.message.content.length - nonThinking.length;
        entry = { ...entry, message: { ...entry.message, content: nonThinking } };
        if (nonThinking.length === 0) {
          if (entry.uuid) {
            droppedUuids.set(entry.uuid, entry.parentUuid ?? null);
          }
          continue;
        }
      }
    }
    out.push(entry);
  }

  const resolveParent = (startUuid) => {
    let cur = startUuid;
    const seen = new Set();
    while (cur && droppedUuids.has(cur)) {
      if (seen.has(cur)) {
        throw new Error(`Cycle detected in dropped parentUuid chain at ${cur}`);
      }
      seen.add(cur);
      cur = droppedUuids.get(cur);
    }
    return cur ?? null;
  };

  for (const [index, entry] of out.entries()) {
    if (entry.parentUuid && droppedUuids.has(entry.parentUuid)) {
      out[index] = { ...entry, parentUuid: resolveParent(entry.parentUuid) };
    }
  }

  return {
    changed: strippedBlocks > 0 || droppedUuids.size > 0,
    lastRealUserIdx,
    strippedBlocks,
    droppedEntries: droppedUuids.size,
    droppedUuids,
    preservedUuids,
    entries: out,
  };
}

function stableEqual(a, b) {
  return a === b || JSON.stringify(a) === JSON.stringify(b);
}

export function verifyStrippedTranscript({
  beforeEntries,
  afterEntries,
  lastRealUserIdx,
  droppedUuids,
  preservedUuids = new Set(),
}) {
  if (!Array.isArray(afterEntries)) {
    throw new Error("afterEntries must be an array");
  }

  const beforeUuidSet = new Set(beforeEntries.map((e) => e.uuid).filter(Boolean));
  const afterUuidSet = new Set(afterEntries.map((e) => e.uuid).filter(Boolean));

  const parentByUuid = new Map();
  for (const e of afterEntries) {
    if (e.uuid) parentByUuid.set(e.uuid, e.parentUuid ?? null);
    if (e.parentUuid) {
      if (droppedUuids && droppedUuids.has(e.parentUuid)) {
        throw new Error(`Dangling parentUuid pointing to dropped entry: ${e.parentUuid}`);
      }
      if (beforeUuidSet.has(e.parentUuid) && !afterUuidSet.has(e.parentUuid)) {
        throw new Error(`Broken parentUuid chain: missing ancestor ${e.parentUuid}`);
      }
    }
  }
  const verified = new Set();
  for (const uuid of parentByUuid.keys()) {
    let cur = parentByUuid.get(uuid);
    const seen = new Set([uuid]);
    while (cur && !verified.has(cur)) {
      if (seen.has(cur)) {
        throw new Error(`Cycle detected in parentUuid chain involving ${cur}`);
      }
      seen.add(cur);
      cur = parentByUuid.get(cur) ?? null;
    }
    for (const id of seen) verified.add(id);
  }

  let afterIdx = 0;
  for (let i = 0; i < beforeEntries.length; i++) {
    const b = beforeEntries[i];
    if (i <= lastRealUserIdx) {
      const a = afterEntries[afterIdx++];
      if (!a || !stableEqual(b, a)) {
        throw new Error(`Prefix entry at index ${i} was unexpectedly modified`);
      }
      continue;
    }

    if (b.type === "assistant" && Array.isArray(b.message?.content)) {
      if (b.uuid && preservedUuids.has(b.uuid)) {
        const a = afterEntries[afterIdx++];
        const bRelinked = a ? { ...b, parentUuid: a.parentUuid } : b;
        if (!a || !stableEqual(bRelinked, a)) {
          throw new Error(`Protected assistant entry ${b.uuid} was unexpectedly modified`);
        }
        continue;
      }
      const nonThinking = b.message.content.filter((c) => !isThinkingBlock(c));
      if (nonThinking.length === 0) {
        if (b.uuid && afterUuidSet.has(b.uuid)) {
          throw new Error(`Empty thinking-only entry ${b.uuid} should have been dropped`);
        }
        continue;
      }
      const a = afterEntries[afterIdx++];
      if (!a) {
        throw new Error(`Missing expected surviving assistant entry at beforeIndex=${i}`);
      }
      if (a.type !== "assistant" || !Array.isArray(a.message?.content)) {
        throw new Error(`Corrupted assistant entry structure at beforeIndex=${i}`);
      }
      if (a.message.content.some(isThinkingBlock)) {
        throw new Error(`Thinking block remained in tail entry ${a.uuid || i}`);
      }
      if (!stableEqual(nonThinking, a.message.content)) {
        throw new Error(`Non-thinking content changed in assistant entry ${a.uuid || i}`);
      }
      const bRest = { ...b, parentUuid: a.parentUuid, message: { ...b.message, content: nonThinking } };
      if (!stableEqual(bRest, a)) {
        throw new Error(`Unexpected field mutation in assistant entry ${a.uuid || i}`);
      }
    } else {
      const a = afterEntries[afterIdx++];
      if (!a) {
        throw new Error(`Missing non-assistant entry at beforeIndex=${i}`);
      }
      const bRelinked = { ...b, parentUuid: a.parentUuid };
      if (!stableEqual(bRelinked, a)) {
        throw new Error(`Non-assistant entry mutated at beforeIndex=${i}`);
      }
    }
  }

  if (afterIdx !== afterEntries.length) {
    throw new Error(`Unexpected extra entries after strip: ${afterEntries.length - afterIdx}`);
  }
}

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

/**
 * 检查磁盘当前原文件是否已被并发追加/修改；仅当仍与 expectedRaw 完全一致时才安全。
 * Verify whether on-disk file was concurrently appended/modified vs expectedRaw.
 */
function isUnmodifiedOnDisk(filePath, expectedStat, expectedRaw, fsOps) {
  try {
    if (!fsOps.existsSync(filePath)) return false;
    const st = fsOps.statSync(filePath);
    if (!statEquals(st, expectedStat)) return false;
    const diskRaw = fsOps.readFileSync(filePath, "utf8");
    return diskRaw === expectedRaw;
  } catch {
    return false;
  }
}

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

const STALE_ABANDONED_LOCK_MS = 30 * 60 * 1000;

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

function openStripLock(lockPath, fsOps, staleLockMs = STALE_ABANDONED_LOCK_MS) {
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

      // 写入/rename 错误后：仅当原文件未发生并发追加且确实受损时才还原，否则保留原文件与备份并告警
      const diskNow = fsOps.existsSync(filePath) ? fsOps.readFileSync(filePath, "utf8") : null;
      if (diskNow === originalRaw) {
        throw writeErr;
      }
      const concurrentlyAppended =
        typeof diskNow === "string" && diskNow.length > originalRaw.length && diskNow.startsWith(originalRaw);
      if (concurrentlyAppended) {
        throw new StripConcurrentWriteError(
          `Write error occurred alongside concurrent append; keeping disk file intact and preserving backup (${writeErr.message})`,
          { backupPath, skippedRestoreDueToConcurrentAppend: true, cause: writeErr.message },
        );
      }
      if (isUnmodifiedOnDisk(filePath, initialStat, originalRaw, fsOps)) {
        throw writeErr;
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

export function verifyPostStripCacheHit({
  prevCacheRead = 0,
  prevCacheWrite = 0,
  nextCacheRead = 0,
  minCacheableTokens = 1024,
  fixedDeltaTokens = 620,
  toleranceTokens = 120,
}) {
  const baseline = prevCacheRead > 0 ? prevCacheRead : prevCacheWrite;
  const minExpected = baseline >= minCacheableTokens ? Math.max(1, baseline - (fixedDeltaTokens + toleranceTokens)) : 0;
  const incomparable =
    nextCacheRead === 0
      ? "no cache read (full cache miss)"
      : nextCacheRead < minCacheableTokens
        ? "cache_read below min_cacheable_prefix_tokens"
        : baseline < minCacheableTokens
          ? "baseline below min_cacheable_prefix_tokens"
          : null;
  if (incomparable) {
    return {
      checked: false,
      comparable: false,
      degrade: false,
      baseline,
      nextCacheRead,
      minExpected,
      reason: `不可比较 / Incomparable: ${incomparable}`,
    };
  }
  const hit = nextCacheRead >= minExpected;
  return {
    checked: true,
    comparable: true,
    hit,
    degrade: !hit,
    baseline,
    nextCacheRead,
    minExpected,
    reason: hit
      ? "Prefix cache hit after tail strip"
      : `Post-strip cache_read (${nextCacheRead}) fell below threshold (${minExpected}, baseline=${baseline})`,
  };
}
