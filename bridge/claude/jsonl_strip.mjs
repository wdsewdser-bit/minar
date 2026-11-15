// 安全尾部思考块剥离器：仅在 Idle 边界且进程退出后执行；写前备份、原子重命名、写后校验与失败自动还原。
// Safe tail thinking stripper: Idle-only after process exit; pre-write backup, atomic rename, post-verify, auto-restore on failure.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';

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

/**
 * 判断转写条目是否为“真实用户输入”（排除 tool_result 与 isMeta 等合成条目）。
 * Determine whether a transcript entry is a real user prompt (excluding tool_result and isMeta synthetic entries).
 */
export function isRealUserEntry(entry) {
  if (!entry || entry.type !== 'user' || entry.isMeta === true || !entry.message) {
    return false;
  }
  const content = entry.message.content;
  if (typeof content === 'string') {
    return true;
  }
  if (Array.isArray(content)) {
    return content.some((c) => c && c.type === 'text');
  }
  return false;
}

/**
 * 解析 JSONL 文本为条目数组；任何一行解析失败均立即报错。
 * Parse JSONL text into entries; throws immediately if any non-empty line is invalid JSON.
 */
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
 * 纯函数：计算剥离最后一个真实用户输入之后的助手思考块，并重挂被删条目的子条目 parentUuid。
 * Pure transform: strip assistant thinking blocks after the last real user prompt and relink parentUuid across dropped entries.
 */
export function stripTailFromEntries(entries) {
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
      entries: cloned,
    };
  }

  let strippedBlocks = 0;
  const droppedUuids = new Map();
  const out = [];

  for (let i = 0; i < cloned.length; i++) {
    const entry = cloned[i];
    if (i > lastRealUserIdx && entry.type === 'assistant' && Array.isArray(entry.message?.content)) {
      const beforeLen = entry.message.content.length;
      const filtered = entry.message.content.filter((c) => !isThinkingBlock(c));
      const removedHere = beforeLen - filtered.length;
      if (removedHere > 0) {
        strippedBlocks += removedHere;
        entry.message.content = filtered;
        if (filtered.length === 0) {
          if (entry.uuid) {
            droppedUuids.set(entry.uuid, entry.parentUuid ?? null);
          }
          continue;
        }
      }
    }
    out.push(entry);
  }

  // 解析跨多个被删条目的祖先 parentUuid，带环保护。
  // Resolve surviving ancestor parentUuid across consecutive dropped entries with cycle protection.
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
    entries: out,
  };
}

function stableEqual(a, b) {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * 写后校验：
 * 1) 条目可解析且结构合法
 * 2) parentUuid 链连续、不指向已删条目且无环
 * 3) 仅最后一个真实用户输入之后的 thinking/redacted_thinking 块被删除，其余内容完全一致
 *
 * Post-write verification:
 * 1) Valid parsed JSON entries
 * 2) Continuous parentUuid chain with no dangling dropped refs and no cycles
 * 3) Only thinking/redacted_thinking blocks after lastRealUserIdx removed; everything else identical
 */
export function verifyStrippedTranscript({ beforeEntries, afterEntries, lastRealUserIdx, droppedUuids }) {
  if (!Array.isArray(afterEntries)) {
    throw new Error('afterEntries must be an array');
  }

  const beforeUuidSet = new Set(beforeEntries.map((e) => e.uuid).filter(Boolean));
  const afterUuidSet = new Set(afterEntries.map((e) => e.uuid).filter(Boolean));

  // 检查 parentUuid 连续性与无环 / Verify parentUuid continuity and acyclicity
  const parentByUuid = new Map();
  for (const e of afterEntries) {
    if (e.uuid) parentByUuid.set(e.uuid, e.parentUuid ?? null);
    if (e.parentUuid) {
      if (droppedUuids && droppedUuids.has(e.parentUuid)) {
        throw new Error(`Dangling parentUuid pointing to dropped entry: ${e.parentUuid}`);
      }
      // 若修改前父链在文件内可达，则修改后父节点必须仍在文件内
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

  // 构建 afterEntries 按索引与 uuid 的对照 / Match entries before & after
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
      const nonThinking = b.message.content.filter((c) => !isThinkingBlock(c));
      if (nonThinking.length === 0) {
        // 原条目全部是 thinking，应被整体删除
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
      // 比较除 message.content 与 parentUuid 外的其他字段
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
 * 原地安全剥离 .jsonl 尾部思考块（写前备份 + 临时文件原子重命名 + 写后校验 + 失败还原）。
 * Safely strip tail thinking blocks in-place (pre-write backup + temp file atomic rename + post-verify + auto-restore).
 */
export function stripTailFile(filePath, options = {}) {
  const {
    guard = null,
    backupDir = null,
    dryRun = false,
    fsOps = fs,
    verifyHook = null,
  } = options;

  // 1. 状态与工具循环保护 / State & tool-loop guard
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

  const originalRaw = fsOps.readFileSync(filePath, 'utf8');
  const beforeEntries = parseTranscriptJsonl(originalRaw);
  const plan = stripTailFromEntries(beforeEntries);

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

  // 2. 先备份 / Create backup before modifying target
  const ts = new Date().toISOString().replace(/[:.]/g, '-');
  const suffix = `bak-${ts}-${crypto.randomBytes(3).toString('hex')}`;
  const targetDir = path.dirname(filePath);
  const baseName = path.basename(filePath);
  let backupPath;
  if (backupDir) {
    fsOps.mkdirSync(backupDir, { recursive: true });
    backupPath = path.join(backupDir, `${baseName}.${suffix}`);
  } else {
    backupPath = path.join(targetDir, `${baseName}.${suffix}`);
  }
  fsOps.writeFileSync(backupPath, originalRaw, 'utf8');

  // 3. 写入同目录临时文件后原子 rename / Write temp file in same dir, then atomic rename
  const newRaw = plan.entries.map((e) => JSON.stringify(e)).join('\n') + '\n';
  const tmpPath = path.join(targetDir, `.${baseName}.tmp-${process.pid}-${crypto.randomBytes(4).toString('hex')}`);

  try {
    fsOps.writeFileSync(tmpPath, newRaw, 'utf8');
    fsOps.renameSync(tmpPath, filePath);
  } catch (writeErr) {
    // 写入或重命名失败：清理临时文件，确保原文件完好；若原文件已被动过则从备份还原
    try {
      if (fsOps.existsSync(tmpPath)) fsOps.unlinkSync(tmpPath);
    } catch { /* ignore cleanup failure */ }
    try {
      const current = fsOps.existsSync(filePath) ? fsOps.readFileSync(filePath, 'utf8') : null;
      if (current !== originalRaw) {
        fsOps.writeFileSync(filePath, originalRaw, 'utf8');
      }
    } catch { /* ignore */ }
    throw writeErr;
  }

  // 4. 写后回读校验，失败立即从备份还原 / Read back and verify; auto-restore from backup on any failure
  try {
    const writtenRaw = fsOps.readFileSync(filePath, 'utf8');
    const afterEntries = parseTranscriptJsonl(writtenRaw);
    verifyStrippedTranscript({
      beforeEntries,
      afterEntries,
      lastRealUserIdx: plan.lastRealUserIdx,
      droppedUuids: plan.droppedUuids,
    });
    if (verifyHook) {
      verifyHook({ filePath, beforeEntries, afterEntries, plan });
    }
  } catch (verifyErr) {
    let restored = false;
    try {
      const backupRaw = fsOps.readFileSync(backupPath, 'utf8');
      const restoreTmp = path.join(targetDir, `.${baseName}.restore-${process.pid}-${crypto.randomBytes(4).toString('hex')}`);
      fsOps.writeFileSync(restoreTmp, backupRaw, 'utf8');
      fsOps.renameSync(restoreTmp, filePath);
      restored = fsOps.readFileSync(filePath, 'utf8') === originalRaw;
    } catch {
      restored = false;
    }
    throw new StripVerificationError(
      `Post-strip verification failed (${verifyErr.message}); restored=${restored}`,
      { restored, backupPath, reason: verifyErr.message }
    );
  }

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

/**
 * 剥离后下一轮缓存命中核对：若 cache_read 未命中前缀，告警并退化关闭本会话尾部剥离。
 * Post-strip cache-hit check: if next turn misses prefix cache, return degrade=true to disable tail strip for this session.
 */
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
