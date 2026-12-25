// Checks after a strip: nothing but thinking is gone, and the provider still knows the beginning of the conversation.

import { isThinkingBlock } from "./plan.mjs";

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
      if (droppedUuids?.has(e.parentUuid)) {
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
