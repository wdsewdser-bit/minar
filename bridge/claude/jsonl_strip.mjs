// 安全尾部思考块剥离器：仅在 Idle 边界且进程退出后执行；写前备份、原子重命名、TOCTOU 复核、写后校验与失败自动还原。
// Safe tail thinking stripper: Idle-only after exit; pre-write backup, atomic rename, mtime/size guard, post-verify, auto-restore.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';

export const DEFAULT_MAX_BACKUPS = 3;

export class StripForbiddenError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = 'StripForbiddenError';
    this.code = 'STRIP_FORBIDDEN_IN_STATE';
    this.details = details;
  }
}

export class StripVerificationError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = 'StripVerificationError';
    this.code = 'TAIL_STRIP_VERIFICATION_FAILED';
    this.details = details;
  }
}

export class StripConcurrentWriteError extends Error {
  constructor(message, details = {}) {
    super(message);
    this.name = 'StripConcurrentWriteError';
    this.code = 'CONCURRENT_TRANSCRIPT_MODIFICATION';
    this.details = details;
  }
}

/**
 * 判断转写条目是否为“真实用户输入”：
 * - 排除 isMeta、toolUseResult 与包含 tool_result 块的条目（即使附带 <system-reminder> text 块）
 * - 识别纯字符串以及图片/文档等非纯文本真实用户输入块
 *
 * Determine whether a transcript entry is a real user prompt:
 * - Excludes isMeta, toolUseResult, and entries containing tool_result (even if paired with <system-reminder> text)
 * - Recognizes string prompts as well as non-text user inputs (image, document, etc.)
 */
export function isRealUserEntry(entry) {
  if (!entry || entry.type !== 'user' || entry.isMeta === true || entry.toolUseResult !== undefined || !entry.message) {
    return false;
  }
  const content = entry.message.content;
  if (typeof content === 'string') {
    return content.length > 0;
  }
  if (Array.isArray(content)) {
    if (content.length === 0) return false;
    if (content.some((c) => c && c.type === 'tool_result')) {
      return false;
    }
    return content.some((c) => c && typeof c.type === 'string' && !isThinkingBlock(c));
  }
  return false;
}

export function parseTranscriptJsonl(rawText) {
  if (typeof rawText !== 'string') {
    throw new Error('Transcript content must be a string');
  }
  const lines = rawText.split(/\r?\n/).filter((l) => l.trim().length > 0);
  return lines.map((line, idx) => {
    try {
      const obj = JSON.parse(line);
      if (!obj || typeof obj !== 'object' || Array.isArray(obj)) {
        throw new Error('Entry must be a JSON object');
      }
      return obj;
    } catch (err) {
      throw new Error(`Invalid JSON at transcript line ${idx + 1}: ${err.message}`);
    }
  });
}

function deepClone(obj) {
  return JSON.parse(JSON.stringify(obj));
}

function isThinkingBlock(block) {
  return block && (block.type === 'thinking' || block.type === 'redacted_thinking');
}

/**
 * 检查最后一个真实用户输入之后的转写尾部是否存在未闭合的 tool_use。
 * Detect any unclosed tool_use in the transcript tail after lastRealUserIdx.
 */
export function findUnclosedTailTools(entries, lastRealUserIdx) {
  const openTools = new Set();
  for (let i = lastRealUserIdx + 1; i < entries.length; i++) {
    const e = entries[i];
    if (e.type === 'assistant' && Array.isArray(e.message?.content)) {
      for (const c of e.message.content) {
        if (c?.type === 'tool_use' && c.id) {
          openTools.add(c.id);
        }
      }
    } else if (e.type === 'user' && Array.isArray(e.message?.content)) {
      for (const c of e.message.content) {
        if (c?.type === 'tool_result' && c.tool_use_id) {
          openTools.delete(c.tool_use_id);
        }
      }
    }
  }
  return [...openTools];
}

/**
 * 纯函数：剥离最后一个真实用户输入之后的助手思考块，并保护受保护 UUID（如 last_assistant_uuid）与链尾不被删空。
 * Pure transform: strip tail assistant thinking blocks, preserving protected UUIDs (e.g. last_assistant_uuid) and unclosed tool guard.
 */
export function stripTailFromEntries(entries, options = {}) {
  const { protectedUuids = [] } = options;
  const protectedSet = new Set((protectedUuids || []).filter(Boolean));
  const cloned = deepClone(entries);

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
      `Refusing to strip transcript containing unclosed tool_use in tail: ${unclosedTools.join(', ')}`,
      { unclosedTools }
    );
  }

  // 找出最后一条助手条目 UUID：若其仅有思考块且受保护或位于链尾无后续非思考子节点，则保留以防悬空
  let lastAssistantIdx = -1;
  for (let i = cloned.length - 1; i > lastRealUserIdx; i--) {
    if (cloned[i]?.type === 'assistant') {
      lastAssistantIdx = i;
      break;
    }
  }

  let strippedBlocks = 0;
  const droppedUuids = new Map();
  const preservedUuids = new Set();
  const out = [];

  for (let i = 0; i < cloned.length; i++) {
    const entry = cloned[i];
    if (i > lastRealUserIdx && entry.type === 'assistant' && Array.isArray(entry.message?.content)) {
      const nonThinking = entry.message.content.filter((c) => !isThinkingBlock(c));
      const hasThinking = nonThinking.length < entry.message.content.length;

      if (hasThinking) {
        const wouldEmpty = nonThinking.length === 0;
        const isProtected = Boolean(entry.uuid && protectedSet.has(entry.uuid));
        const isTerminalAssistantTip = i === lastAssistantIdx && wouldEmpty;

        // 若删除思考块会清空已上报的 last_assistant_uuid 或链尾条目，保留该条目不动以防 UUID 悬空
        if (wouldEmpty && (isProtected || isTerminalAssistantTip)) {
          if (entry.uuid) preservedUuids.add(entry.uuid);
          out.push(entry);
          continue;
        }

        strippedBlocks += entry.message.content.length - nonThinking.length;
        entry.message.content = nonThinking;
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

  for (const entry of out) {
    if (entry.parentUuid && droppedUuids.has(entry.parentUuid)) {
      entry.parentUuid = resolveParent(entry.parentUuid);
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
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * 写后校验：JSON 可解析、parentUuid 链连续无环、仅允许范围内的尾轮思考块被移除。
 * Post-write verification: valid JSON, continuous acyclic parentUuid chain, only expected tail thinking blocks removed.
 */
export function verifyStrippedTranscript({
  beforeEntries,
  afterEntries,
  lastRealUserIdx,
  droppedUuids,
  preservedUuids = new Set(),
}) {
  if (!Array.isArray(afterEntries)) {
    throw new Error('afterEntries must be an array');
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
  for (const uuid of parentByUuid.keys()) {
    let cur = parentByUuid.get(uuid);
    const seen = new Set([uuid]);
    while (cur) {
      if (seen.has(cur)) {
        throw new Error(`Cycle detected in parentUuid chain involving ${cur}`);
      }
      seen.add(cur);
      cur = parentByUuid.get(cur) ?? null;
    }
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

    if (b.type === 'assistant' && Array.isArray(b.message?.content)) {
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
      if (a.type !== 'assistant' || !Array.isArray(a.message?.content)) {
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

/**
 * 轮转历史 .bak-* 备份，只保留最近 maxBackups 份以防磁盘膨胀。
 * Rotate historical .bak-* backups, keeping only the most recent maxBackups copies.
 */
function rotateBackups(dir, baseName, maxBackups, fsOps) {
  if (!Number.isInteger(maxBackups) || maxBackups < 1) return [];
  const prefix = `${baseName}.bak-`;
  const candidates = fsOps
    .readdirSync(dir)
    .filter((f) => f.startsWith(prefix))
    .sort(); // ISO 时间戳前缀可直接按字典序升序排列
  const removed = [];
  while (candidates.length > maxBackups) {
    const oldest = candidates.shift();
    const oldestPath = path.join(dir, oldest);
    try {
      fsOps.unlinkSync(oldestPath);
      removed.push(oldestPath);
    } catch { /* ignore cleanup error */ }
  }
  return removed;
}

/**
 * 原地安全剥离 .jsonl 尾部思考块（状态门禁 + 先备份 + 原子 write/rename + mtime/size TOCTOU 复核 + 写后校验还原 + 备份轮转）。
 * Safely strip tail thinking blocks in-place (guard + backup + temp write + mtime/size check + atomic rename + verify/restore + backup rotation).
 */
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
  } = options;

  if (guard) {
    const { state, activeProcess, activeQuery, hasOpenTools } = guard;
    if (state !== 'Idle' || activeProcess || activeQuery || hasOpenTools) {
      throw new StripForbiddenError(
        `Refusing to strip transcript in state=${state} (activeProcess=${Boolean(activeProcess)}, activeQuery=${Boolean(activeQuery)}, hasOpenTools=${Boolean(hasOpenTools)})`,
        { state, activeProcess: Boolean(activeProcess), activeQuery: Boolean(activeQuery), hasOpenTools: Boolean(hasOpenTools) }
      );
    }
  }

  if (!filePath || !fsOps.existsSync(filePath)) {
    throw new Error(`Transcript file not found: ${filePath}`);
  }

  const initialStat = fsOps.statSync(filePath);
  const originalRaw = fsOps.readFileSync(filePath, 'utf8');
  const beforeEntries = parseTranscriptJsonl(originalRaw);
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

  // 1. 先备份 / Pre-write backup
  const ts = new Date().toISOString().replace(/[:.]/g, '-');
  const suffix = `bak-${ts}-${crypto.randomBytes(3).toString('hex')}`;
  const targetDir = path.dirname(filePath);
  const baseName = path.basename(filePath);
  const actualBackupDir = backupDir || targetDir;
  if (backupDir) {
    fsOps.mkdirSync(backupDir, { recursive: true });
  }
  const backupPath = path.join(actualBackupDir, `${baseName}.${suffix}`);
  fsOps.writeFileSync(backupPath, originalRaw, 'utf8');

  // 2. 写同目录临时文件 -> 并发修改复核(mtimeMs/size) -> 原子 rename
  const newRaw = plan.entries.map((e) => JSON.stringify(e)).join('\n') + '\n';
  const tmpPath = path.join(targetDir, `.${baseName}.tmp-${process.pid}-${crypto.randomBytes(4).toString('hex')}`);

  try {
    fsOps.writeFileSync(tmpPath, newRaw, 'utf8');
    if (beforeRenameHook) {
      beforeRenameHook({ filePath, tmpPath, backupPath });
    }
    const currentStat = fsOps.statSync(filePath);
    if (currentStat.mtimeMs !== initialStat.mtimeMs || currentStat.size !== initialStat.size) {
      throw new StripConcurrentWriteError(
        `Transcript modified concurrently before rename (mtime ${initialStat.mtimeMs}->${currentStat.mtimeMs}, size ${initialStat.size}->${currentStat.size})`,
        { initialStat, currentStat }
      );
    }
    fsOps.renameSync(tmpPath, filePath);
  } catch (writeErr) {
    try {
      if (fsOps.existsSync(tmpPath)) fsOps.unlinkSync(tmpPath);
    } catch { /* ignore cleanup failure */ }
    if (!(writeErr instanceof StripConcurrentWriteError)) {
      try {
        const current = fsOps.existsSync(filePath) ? fsOps.readFileSync(filePath, 'utf8') : null;
        if (current !== originalRaw) {
          fsOps.writeFileSync(filePath, originalRaw, 'utf8');
        }
      } catch { /* ignore */ }
    }
    throw writeErr;
  }

  // 3. 写后校验，失败则从备份原子还原并清理恢复临时文件
  try {
    const writtenRaw = fsOps.readFileSync(filePath, 'utf8');
    const afterEntries = parseTranscriptJsonl(writtenRaw);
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
  } catch (verifyErr) {
    let restored = false;
    const restoreTmp = path.join(targetDir, `.${baseName}.restore-${process.pid}-${crypto.randomBytes(4).toString('hex')}`);
    try {
      const backupRaw = fsOps.readFileSync(backupPath, 'utf8');
      fsOps.writeFileSync(restoreTmp, backupRaw, 'utf8');
      fsOps.renameSync(restoreTmp, filePath);
      restored = fsOps.readFileSync(filePath, 'utf8') === originalRaw;
    } catch {
      try {
        if (fsOps.existsSync(restoreTmp)) fsOps.unlinkSync(restoreTmp);
      } catch { /* ignore */ }
      restored = false;
    }
    throw new StripVerificationError(
      `Post-strip verification failed (${verifyErr.message}); restored=${restored}`,
      { restored, backupPath, reason: verifyErr.message }
    );
  }

  // 4. 成功后轮转历史备份，防止磁盘膨胀 / Rotate old backups on success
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
  if (baseline < minCacheableTokens) {
    return {
      checked: false,
      hit: true,
      degrade: false,
      baseline,
      nextCacheRead,
      minExpected: 0,
      reason: 'Below min_cacheable_prefix_tokens; skipping cache-hit check',
    };
  }
  const minExpected = Math.max(1, baseline - (fixedDeltaTokens + toleranceTokens));
  const hit = nextCacheRead >= minExpected;
  return {
    checked: true,
    hit,
    degrade: !hit,
    baseline,
    nextCacheRead,
    minExpected,
    reason: hit
      ? 'Prefix cache hit after tail strip'
      : `Post-strip cache_read (${nextCacheRead}) fell below threshold (${minExpected}, baseline=${baseline})`,
  };
}
