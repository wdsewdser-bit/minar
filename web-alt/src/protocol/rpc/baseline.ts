import type { DurableEvent, LiveBlock, SnapshotChunk } from "../types.ts";

export interface AssembledBaseline {
  subscriptionKey: string;
  cutGseq: string;
  timeline: DurableEvent[];
  liveBlocks: LiveBlock[];
  /** Requested session streams, including streams with no events in this cut. */
  sessionIds?: readonly string[];
  historyBeforeSeq?: string;
}

export class IncompleteBaselineError extends Error {}

/** Restore canonical final bodies without losing the original interleaved part layout. */
function restoreBaselineBodies(events: DurableEvent[]): DurableEvent[] {
  if (!events.some((event) => event.type === "message.finalized" && event.data.baseline_from_parts)) return events;
  const parts = new Map<string, { gseq: string; text: string }[]>();
  return events.map((event) => {
    const data = event.data;
    const key = (kind: unknown) => JSON.stringify([event.stream_id, data.message_id, kind]);
    if (
      event.type === "message.part" &&
      (data.kind === "text" || data.kind === "reasoning") &&
      typeof data.text === "string"
    ) {
      const id = key(data.kind);
      const rows = parts.get(id) ?? [];
      rows.push({ gseq: event.gseq, text: data.text });
      parts.set(id, rows);
    } else if (event.type === "message.finalized") {
      const { baseline_from_parts: references, ...rest } = data;
      for (const field of ["text", "reasoning"] as const) {
        const id = key(field);
        const rows = parts.get(id);
        parts.delete(id);
        const first = (references as Record<string, unknown> | undefined)?.[field];
        if (typeof first !== "string") continue;
        const start = rows?.findIndex((row) => row.gseq === first) ?? -1;
        if (!rows || start < 0) throw new IncompleteBaselineError("Missing baseline message parts");
        rest[field] = rows
          .slice(start)
          .map((row) => row.text)
          .join("");
      }
      if (references) return { ...event, data: rest };
    }
    return event;
  });
}

export class BaselineAssembler {
  private subscriptionKey: string | null = null;
  private cutGseq: string | null = null;
  private chunks = new Map<number, SnapshotChunk>();
  private finalIndex: number | null = null;
  private syncedGseq: string | null = null;

  pushChunk(chunk: SnapshotChunk): void {
    const idx = Number.parseInt(chunk.chunk_index, 10);
    if (!Number.isFinite(idx) || idx < 0 || String(idx) !== chunk.chunk_index) {
      throw new Error(`Invalid chunk_index: ${chunk.chunk_index}`);
    }
    if (
      this.subscriptionKey !== null &&
      (this.subscriptionKey !== chunk.subscription_key || this.cutGseq !== chunk.cut_gseq)
    ) {
      this.discard();
    }
    this.subscriptionKey = chunk.subscription_key;
    this.cutGseq = chunk.cut_gseq;
    this.chunks.set(idx, chunk);
    if (chunk.complete) {
      this.finalIndex = idx;
    }
  }

  markSynced(subscriptionKey: string, gseq: string): void {
    if (this.subscriptionKey === null) {
      this.subscriptionKey = subscriptionKey;
      this.cutGseq = gseq;
    }
    if (this.subscriptionKey === subscriptionKey && this.cutGseq === gseq) {
      this.syncedGseq = gseq;
    }
  }

  /** The server can reproduce durable chunks; live snapshots are refreshed. */
  retainCheckpoint(): string | undefined {
    let latest: { index: number; token: string } | undefined;
    for (let index = 0; this.chunks.has(index); ++index) {
      const token = this.chunks.get(index)!.baseline_checkpoint;
      if (typeof token === "string" && token) latest = { index, token };
    }
    if (!latest) return undefined;
    for (const index of this.chunks.keys()) if (index > latest.index) this.chunks.delete(index);
    this.finalIndex = null;
    this.syncedGseq = null;
    return latest.token;
  }

  hasPartial(): boolean {
    return this.chunks.size > 0 || this.syncedGseq !== null;
  }

  isReady(): boolean {
    if (
      this.subscriptionKey === null ||
      this.cutGseq === null ||
      this.finalIndex === null ||
      this.syncedGseq === null
    ) {
      return false;
    }
    if (this.chunks.size !== this.finalIndex + 1) {
      return false;
    }
    for (let i = 0; i <= this.finalIndex; i++) {
      if (!this.chunks.has(i)) return false;
    }
    return true;
  }

  commit(): AssembledBaseline {
    if (!this.isReady() || this.finalIndex === null || !this.subscriptionKey || !this.cutGseq) {
      throw new Error("Baseline is not complete");
    }
    const timeline: DurableEvent[] = [];
    const liveBlocks: LiveBlock[] = [];
    for (let i = 0; i <= this.finalIndex; i++) {
      const chunk = this.chunks.get(i)!;
      if (Array.isArray(chunk.timeline)) {
        timeline.push(...chunk.timeline);
      }
      if (Array.isArray(chunk.live_blocks)) {
        liveBlocks.push(...chunk.live_blocks);
      }
    }
    const result: AssembledBaseline = {
      subscriptionKey: this.subscriptionKey,
      cutGseq: this.cutGseq,
      timeline: restoreBaselineBodies(timeline),
      liveBlocks,
      ...(this.chunks.get(0)?.history_before_seq ? { historyBeforeSeq: this.chunks.get(0)!.history_before_seq } : {}),
    };
    this.discard();
    return result;
  }

  discard(): void {
    this.subscriptionKey = null;
    this.cutGseq = null;
    this.chunks.clear();
    this.finalIndex = null;
    this.syncedGseq = null;
  }
}
