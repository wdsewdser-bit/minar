import type { LiveBlock, SessionLiveBlock, SessionView } from "../types.ts";
import { compareDecimal } from "./cache.ts";

// Blocks arrive many times per second and the message list rarely changes, so its finished ids are kept per list.
const finishedIds = new WeakMap<SessionView["messages"], Set<string>>();

function isFinished(messages: SessionView["messages"], messageId: string): boolean {
  let ids = finishedIds.get(messages);
  if (!ids) {
    ids = new Set(messages.filter((message) => message.finalized).map((message) => message.message_id));
    finishedIds.set(messages, ids);
  }
  return ids.has(messageId);
}

const positive = (value: number | undefined) => (value && value > 0 ? value : undefined);

/**
 * The live block of a message after the server sent a newer state of it. Undefined when that state is out of date:
 * an older revision, or a message that is already final.
 */
export function nextLiveBlock(
  session: Pick<SessionView, "messages" | "liveBlocks" | "lastSeq">,
  block: LiveBlock,
): SessionLiveBlock | undefined {
  if (isFinished(session.messages, block.message_id)) return undefined;
  const prev = session.liveBlocks[block.message_id];
  const order = prev ? compareDecimal(block.rev, prev.rev) : 1;
  if (order < 0) return undefined;
  // The server leaves out a count that no longer applies, so an earlier value must not survive the merge.
  const thinkingTokens = positive(block.thinking_tokens);
  const reasoning = block.reasoning ?? prev?.reasoning;
  const changed =
    order > 0 || block.text !== prev.text || reasoning !== prev.reasoning || thinkingTokens !== prev.thinking_tokens;
  const hasContent = !!block.text || !!reasoning || !!thinkingTokens;
  return {
    ...prev,
    ...block,
    reasoning,
    role: block.role ?? prev?.role ?? "assistant",
    thinking_tokens: thinkingTokens,
    updated_at_ms: positive(block.updated_at_ms),
    lastEventSeq: changed && hasContent ? session.lastSeq : prev?.lastEventSeq,
  };
}
