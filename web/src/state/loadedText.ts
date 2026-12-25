import type { DurableEvent, SessionView } from "../types.ts";

export function carriesMessageText(event: DurableEvent): boolean {
  return event.type === "message.finalized" || event.type === "input.enqueued";
}

export interface LoadedFinalizedContent {
  text?: string;
  reasoning?: string;
}

export function loadedFinalizedText(previous: SessionView | undefined): Map<string, LoadedFinalizedContent> {
  const loaded = new Map<string, LoadedFinalizedContent>();
  for (const event of previous?.events ?? []) {
    const entry: LoadedFinalizedContent = {};
    if (carriesMessageText(event) && event.data.content_deferred === false && typeof event.data.text === "string") {
      entry.text = event.data.text;
    }
    if (
      event.type === "message.finalized" &&
      event.data.reasoning_deferred === false &&
      typeof event.data.reasoning === "string"
    ) {
      entry.reasoning = event.data.reasoning;
    }
    if (entry.text !== undefined || entry.reasoning !== undefined) {
      loaded.set(event.event_id, entry);
    }
  }
  return loaded;
}

export function hydrateReplayEvent(event: DurableEvent, loaded?: Map<string, LoadedFinalizedContent>): DurableEvent {
  const entry = loaded?.get(event.event_id);
  if (!entry) return event;
  let nextData: Record<string, unknown> | undefined;
  if (carriesMessageText(event) && event.data.content_deferred === true && entry.text !== undefined) {
    nextData = { ...(nextData ?? event.data), text: entry.text, content_deferred: false };
  }
  if (event.type === "message.finalized" && event.data.reasoning_deferred === true && entry.reasoning !== undefined) {
    nextData = { ...(nextData ?? event.data), reasoning: entry.reasoning, reasoning_deferred: false };
  }
  return nextData ? { ...event, data: nextData } : event;
}
