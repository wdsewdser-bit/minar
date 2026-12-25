// Which thinking blocks of a transcript can go, and what the file looks like without them.

import { StripForbiddenError } from "./errors.mjs";

export function isRealUserEntry(entry) {
  if (entry?.type !== "user" || entry.isMeta === true || entry.toolUseResult !== undefined || !entry.message) {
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

export function isThinkingBlock(block) {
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
