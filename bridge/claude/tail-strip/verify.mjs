// Checks after a strip: nothing but thinking is gone, and the provider still knows the beginning of the conversation.

import { isThinkingBlock } from "./plan.mjs";

const hasBlocks = (entry) => entry.type === "assistant" && Array.isArray(entry.message?.content);
const isThinkingOnly = (entry) =>
  hasBlocks(entry) && entry.message.content.length > 0 && entry.message.content.every(isThinkingBlock);
const uuidsOf = (entries) => new Set(entries.map((entry) => entry.uuid).filter(Boolean));

export function verifyStrippedTranscript({
  beforeEntries,
  afterEntries,
  lastRealUserIdx,
  droppedUuids,
  preservedUuids,
}) {
  const kept = uuidsOf(afterEntries);
  verifyParents(afterEntries, { known: uuidsOf(beforeEntries), kept, droppedUuids });

  let next = 0;
  for (const [index, before] of beforeEntries.entries()) {
    const name = before.uuid || `at index ${index}`;
    const inTail = index > lastRealUserIdx;
    const isPreserved = !inTail || preservedUuids.has(before.uuid);
    if (!isPreserved && isThinkingOnly(before)) {
      if (kept.has(before.uuid)) throw new Error(`Entry ${name} has nothing but thinking and is still there`);
      continue;
    }
    const after = afterEntries[next++];
    if (!after) throw new Error(`Entry ${name} is missing`);
    const expected = inTail ? { ...before, parentUuid: after.parentUuid } : before;
    if (!isPreserved && hasBlocks(before)) {
      expected.message = { ...before.message, content: before.message.content.filter((c) => !isThinkingBlock(c)) };
    }
    if (expected !== after && JSON.stringify(expected) !== JSON.stringify(after)) {
      throw new Error(`Entry ${name} is not what is left of it without its thinking`);
    }
  }
  if (next !== afterEntries.length) throw new Error(`${afterEntries.length - next} entries too many`);
}

/** Each entry still has its parent, and the way from parent to parent has an end. */
function verifyParents(entries, { known, kept, droppedUuids }) {
  const parents = new Map();
  for (const { uuid, parentUuid } of entries) {
    if (uuid) parents.set(uuid, parentUuid ?? null);
    if (droppedUuids.has(parentUuid) || (known.has(parentUuid) && !kept.has(parentUuid))) {
      throw new Error(`Entry ${uuid} has lost its parent ${parentUuid}`);
    }
  }
  const verified = new Set();
  for (const uuid of parents.keys()) {
    const path = new Set();
    for (let at = uuid; at && !verified.has(at); at = parents.get(at)) {
      if (path.has(at)) throw new Error(`The parents of entry ${uuid} form a circle at ${at}`);
      path.add(at);
    }
    for (const id of path) verified.add(id);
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
