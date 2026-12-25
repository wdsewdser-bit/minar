// Only constructed for a Minar Ultra recipient. SDK-native nested tool batches
// have their own request stream and are filtered out by the caller.
export function teamUpdates(endpoint, token, warn, hostCall = (work) => work()) {
  if (!endpoint || !token) return null;
  const call = async (body) => {
    const res = await fetch(endpoint, {
      method: "POST",
      headers: { "content-type": "application/json", "x-harness-mcp-token": token },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(1000),
    });
    if (!res.ok) throw Error("Team mailbox HTTP " + res.status);
    return res;
  };
  // The SDK may already be in its hook while stdout frames for the tool-using
  // request are still buffered. Identify that request by the batch's tool IDs,
  // not by wall-clock order or "any assistant frame after the callback".
  let pending, producer;
  const offer = async (op = "offer") => {
    try {
      const update = await hostCall(async () => (await call({ op })).json());
      return update.text && Number.isSafeInteger(update.through) && update.through > 0 ? update : null;
    } catch {
      warn("ULTRA_OFFER_FAILED", "Team updates could not be read; the cursor was not advanced.");
      return null;
    }
  };
  const sent = (through) =>
    hostCall(() => call({ op: "sent", through })).catch(() =>
      warn("ULTRA_SENT_UNCONFIRMED", "Team delivery cursor was not confirmed; the batch can be offered again."),
    );
  return {
    offer,
    sent,
    async append(decision, batch) {
      const tools = batch?.tool_calls?.map((c) => c.tool_use_id).filter(Boolean);
      if (!batch?.session_id || !tools?.length) return decision;
      const update = await offer();
      if (!update) return decision;
      pending = { native: batch.session_id, tools, through: update.through };
      const prior = decision.hookSpecificOutput;
      return {
        ...decision,
        hookSpecificOutput: {
          ...prior,
          hookEventName: "PostToolBatch",
          additionalContext: [prior?.additionalContext, update.text].filter(Boolean).join("\n\n"),
        },
      };
    },
    frame(msg) {
      if (msg.parent_tool_use_id || !msg.session_id) return;
      if (msg.type === "assistant" && msg.message?.id && msg.message.model !== "<synthetic>") {
        const tools = msg.message.content?.filter((c) => c.type === "tool_use").map((c) => c.id);
        if (tools?.length) {
          if (producer?.id !== msg.message.id || producer.native !== msg.session_id) {
            producer = { native: msg.session_id, id: msg.message.id, tools: new Set() };
          }
          for (const id of tools) producer.tools.add(id);
        }
      }
      const start = msg.type === "stream_event" && msg.event?.type === "message_start" && msg.event.message;
      if (
        !pending ||
        !start?.id ||
        start.model === "<synthetic>" ||
        producer?.native !== pending.native ||
        msg.session_id !== pending.native ||
        start.id === producer.id ||
        !pending.tools.every((id) => producer.tools.has(id))
      )
        return;
      const { through } = pending;
      pending = null;
      return sent(through);
    },
  };
}
