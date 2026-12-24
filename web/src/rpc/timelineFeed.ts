import { compareSeq } from "../lib/seq.ts";
import type { Cursor, DurableEvent, LiveBlock, LiveBlockDelta, SnapshotChunk } from "../types.ts";
import { BaselineAssembler } from "./baseline.ts";
import type { HarnessRpcClient, RpcNotification } from "./client.ts";
import { RpcError } from "./codec.ts";

/** The subscription of one page: the session it follows, how far the log is applied and the live blocks on top of it. */
export class TimelineFeed {
  private readonly client: Pick<HarnessRpcClient, "isConnected" | "initResult" | "call">;
  private readonly notify: (note: RpcNotification) => void;

  constructor(client: TimelineFeed["client"], notify: TimelineFeed["notify"]) {
    this.client = client;
    this.notify = notify;
  }

  /** Follows the same sessions again after a new connection. */
  async resubscribe(): Promise<void> {
    if (this.subscribedSessions.length > 0 || this.includeGlobal)
      await this.subscribe(this.subscribedSessions, this.includeGlobal);
  }

  /** The next subscription starts from the beginning. */
  restart(): void {
    this.discardPartialBaseline();
    this.appliedCursor = null;
  }

  /** The server accepted a subscription: it sends every live block again. */
  accepted(): void {
    this.liveBases.clear();
  }

  /** The socket ended by itself. An unfinished baseline goes on after the reconnect when the server can do that. */
  interrupted(revoked: boolean): void {
    const init = this.client.initResult;
    // While idle (handshake, catalog), the parts that are here already wait for the next attempt.
    if (revoked) this.discardPartialBaseline();
    else if (this.subscribePhase === "baseline_pending") {
      if (init?.capabilities.baseline_resume_v1 && this.assembler.retainCheckpoint())
        this.partialBaselineEpoch = init.log_epoch;
      else this.discardPartialBaseline();
    }
    this.end("WebSocket closed during subscription");
  }

  /** The page closes the connection. */
  stop(): void {
    this.discardPartialBaseline();
    this.end("Connection disconnected");
  }

  private end(reason: string): void {
    this.liveBases.clear();
    this.subscribePhase = "idle";
    this.timelineSync?.reject(new Error(reason));
  }

  private assembler = new BaselineAssembler();

  private partialBaselineEpoch: string | undefined;

  // Wire bases belong to the subscription, not the UI projection. E.g. a late
  // run.finished may clear the displayed live blocks while the next run streams.
  private liveBases = new Map<string, LiveBlock>();

  private liveResyncPending = false;

  private activeSubscribeMode: "baseline" | "resume" = "baseline";

  private subscribePhase: "idle" | "baseline_pending" | "resume_pending" | "live" = "idle";

  private subscribedSessions: string[] = [];

  private includeGlobal = true;

  private timelineTarget: string | null = null;

  private timelineInFlight: Promise<void> | null = null;

  private timelineBaselineRequested = false;

  private timelineSync?: { resolve: () => void; reject: (error: Error) => void };

  // A successful handshake does not prove a corrupt replay can be consumed.
  replayFailures = 0;

  appliedCursor: Cursor | null = null;

  /** Keep only one timeline subscribed. Serialize changes through the replay barrier,
   * not merely the RPC acceptance, so a new selection cannot discard in-flight chunks. */
  rebaselineTimeline(): Promise<void> {
    this.appliedCursor = null;
    this.timelineBaselineRequested = true;
    return this.setTimelineSession(this.timelineTarget);
  }

  setTimelineSession(id: string | null): Promise<void> {
    this.timelineTarget = id;
    if (this.timelineInFlight) return this.timelineInFlight;
    const run = async () => {
      while (this.client.isConnected) {
        const target = this.timelineTarget;
        const same =
          target === null
            ? this.subscribedSessions.length === 0
            : this.subscribedSessions.length === 1 && this.subscribedSessions[0] === target;
        const force = this.timelineBaselineRequested;
        this.timelineBaselineRequested = false;
        if (same && this.subscribePhase === "live" && !force) return;
        if (!same || force) {
          this.appliedCursor = null;
          this.discardPartialBaseline();
        }
        const synced = new Promise<void>((resolve, reject) => {
          this.timelineSync = { resolve, reject };
        });
        try {
          await Promise.all([this.subscribe(target ? [target] : [], true), synced]);
        } finally {
          this.timelineSync = undefined;
        }
        if (target === this.timelineTarget && !this.timelineBaselineRequested) return;
      }
    };
    // Set the in-flight marker before a synchronous WebSocket callback can reenter.
    this.timelineInFlight = Promise.resolve()
      .then(run)
      .finally(() => {
        this.timelineInFlight = null;
      });
    return this.timelineInFlight;
  }

  discardPartialBaseline(): void {
    this.assembler.discard();
    this.partialBaselineEpoch = undefined;
  }

  async subscribe(
    sessionIds: string[],
    includeGlobal = true,
  ): Promise<{ subscription_key: string; mode: "baseline" | "resume"; cut_gseq: string }> {
    const sessions = Array.from(new Set(sessionIds)).sort();
    const same =
      this.includeGlobal === includeGlobal &&
      sessions.length === this.subscribedSessions.length &&
      sessions.every((id, index) => this.subscribedSessions[index] === id);
    const checkpoint =
      same &&
      this.client.initResult?.capabilities.baseline_resume_v1 &&
      this.partialBaselineEpoch === this.client.initResult.log_epoch
        ? this.assembler.retainCheckpoint()
        : undefined;
    this.subscribedSessions = sessions;
    this.includeGlobal = includeGlobal;
    if (!checkpoint) this.discardPartialBaseline();

    const canResume =
      !checkpoint &&
      this.appliedCursor !== null &&
      this.client.initResult !== null &&
      this.appliedCursor.log_epoch === this.client.initResult.log_epoch;

    if (canResume && this.appliedCursor) {
      this.activeSubscribeMode = "resume";
      this.subscribePhase = "resume_pending";
      try {
        return await this.client.call("event.subscribe", {
          session_ids: this.subscribedSessions,
          include_global: includeGlobal,
          mode: "resume",
          cursor: this.appliedCursor,
        });
      } catch (err) {
        if (
          err instanceof RpcError &&
          (err.codeName === "CURSOR_EXPIRED" || err.codeName === "RESET_REQUIRED" || err.codeName === "CURSOR_AHEAD")
        ) {
          this.appliedCursor = null;
        } else {
          this.subscribePhase = "idle";
          throw err;
        }
      }
    }

    this.activeSubscribeMode = "baseline";
    this.subscribePhase = "baseline_pending";
    const params = { session_ids: this.subscribedSessions, include_global: includeGlobal, mode: "baseline" as const };
    if (checkpoint) {
      try {
        return await this.client.call("event.subscribe", { ...params, baseline_checkpoint: checkpoint });
      } catch (err) {
        // A restarted server or a pruned log can no longer honor the fixed cut.
        if (
          !(err instanceof RpcError) ||
          !["RESET_REQUIRED", "CURSOR_EXPIRED", "CURSOR_AHEAD"].includes(err.codeName)
        ) {
          this.subscribePhase = "idle";
          throw err;
        }
        this.discardPartialBaseline();
      }
    }
    try {
      return await this.client.call("event.subscribe", params);
    } catch (err) {
      // 被拒时复位，避免阶段卡在 baseline_pending 使游标永不前进。
      // Reset on rejection so the phase never sticks at baseline_pending.
      this.subscribePhase = "idle";
      throw err;
    }
  }

  private rememberLive(block: LiveBlock): void {
    if (this.client.initResult?.capabilities.live_block_delta_v1) {
      this.liveBases.set(block.message_id, block);
    }
  }

  private applyLiveDelta(d: LiveBlockDelta): void {
    const prev = this.liveBases.get(d.message_id);
    const isCanonical = (s: string) => /^(0|[1-9][0-9]*)$/.test(s);
    const gt = (a: string, b: string) => a.length > b.length || (a.length === b.length && a > b);
    if (!prev || prev.session_id !== d.session_id || prev.rev !== d.base_rev) {
      const forwardGap =
        isCanonical(d.base_rev) &&
        ((!prev && d.base_rev !== "0") ||
          (!!prev && prev.session_id === d.session_id && isCanonical(prev.rev) && gt(d.base_rev, prev.rev)));
      if (
        forwardGap &&
        this.client.isConnected &&
        this.subscribePhase === "live" &&
        this.timelineTarget === d.session_id &&
        !this.liveResyncPending
      ) {
        this.liveResyncPending = true;
        void this.rebaselineTimeline()
          .catch(() => {})
          .finally(() => {
            this.liveResyncPending = false;
          });
      }
      return;
    }
    // The server sends canonical decimal strings. Compare without JS number rounding.
    if (!isCanonical(d.rev) || !gt(d.rev, prev.rev)) return;
    const apply = (value: string, change: typeof d.text) =>
      !change ? value : "append" in change ? value + change.append : change.replace;
    const block: LiveBlock = {
      ...prev,
      rev: d.rev,
      text: apply(prev.text, d.text),
      reasoning: d.reasoning ? apply(prev.reasoning ?? "", d.reasoning) : prev.reasoning,
      thinking_tokens:
        d.thinking_tokens !== undefined
          ? d.thinking_tokens > 0
            ? d.thinking_tokens
            : undefined
          : prev.thinking_tokens,
      updated_at_ms:
        d.updated_at_ms !== undefined ? (d.updated_at_ms > 0 ? d.updated_at_ms : undefined) : prev.updated_at_ms,
    };
    this.rememberLive(block);
    this.notify({ type: "stream.snapshot", block });
  }

  /** The reducer receives the exact resume point we will publish, including
   * the old point during partial resume. A thrown dispatch never acknowledges. */
  private deliverTimeline(note: RpcNotification, cursor: Cursor | null): void {
    this.notify(note);
    if (!this.timelineBaselineRequested) this.appliedCursor = cursor;
  }

  // Notification delivery is synchronous. Only acknowledge a cut after the reducer
  // accepts it; a thrown callback must leave the previous resume point intact.
  private commitBaseline(logEpoch: string): void {
    const baseline = { ...this.assembler.commit(), sessionIds: [...this.subscribedSessions] };
    this.partialBaselineEpoch = undefined;
    this.deliverTimeline(
      { type: "baseline.commit", baseline, logEpoch },
      {
        subscription_key: baseline.subscriptionKey,
        log_epoch: logEpoch,
        gseq: baseline.cutGseq,
      },
    );
    for (const block of baseline.liveBlocks) this.rememberLive(block);
    this.subscribePhase = "live";
    this.replayFailures = 0;
    this.timelineSync?.resolve();
  }

  // biome-ignore lint/suspicious/noExplicitAny: each notification method has its own params
  receive(method: string, params: any): void {
    const logEpoch = this.client.initResult?.log_epoch ?? this.appliedCursor?.log_epoch ?? "";
    switch (method) {
      case "subscription.snapshot": {
        this.assembler.pushChunk(params as SnapshotChunk);
        if (this.assembler.isReady()) this.commitBaseline(logEpoch);
        break;
      }
      case "subscription.synced": {
        const subKey = String(params.subscription_key ?? "");
        const gseq = String(params.gseq ?? "0");
        const epoch = String(params.log_epoch ?? logEpoch);
        if (this.activeSubscribeMode === "baseline") {
          this.assembler.markSynced(subKey, gseq);
          if (this.assembler.isReady()) this.commitBaseline(epoch);
        } else {
          this.deliverTimeline(
            { type: "resume.synced", subscriptionKey: subKey, gseq, logEpoch: epoch },
            { subscription_key: subKey, log_epoch: epoch, gseq },
          );
          this.subscribePhase = "live";
          this.replayFailures = 0;
          this.timelineSync?.resolve();
        }
        break;
      }
      case "subscription.watermark": {
        const subKey = String(params.subscription_key ?? "");
        const gseq = String(params.gseq ?? "0");
        const epoch = String(params.log_epoch ?? logEpoch);
        this.deliverTimeline(
          { type: "watermark", subscriptionKey: subKey, gseq, logEpoch: epoch },
          { subscription_key: subKey, log_epoch: epoch, gseq },
        );
        this.subscribePhase = "live";
        break;
      }
      case "event": {
        const evt = params as DurableEvent;
        const advance =
          this.subscribePhase === "live" &&
          this.appliedCursor &&
          evt.gseq &&
          compareSeq(evt.gseq, this.appliedCursor.gseq) > 0;
        const cursor = advance && this.appliedCursor ? { ...this.appliedCursor, gseq: evt.gseq } : this.appliedCursor;
        this.deliverTimeline({ type: "event", event: evt }, cursor);
        if (evt.type === "message.finalized" && typeof evt.data.message_id === "string") {
          this.liveBases.delete(evt.data.message_id);
        }
        break;
      }
      case "stream.snapshot": {
        const block = params as LiveBlock;
        this.rememberLive(block);
        this.notify({ type: "stream.snapshot", block });
        break;
      }
      case "stream.delta": {
        this.applyLiveDelta(params as LiveBlockDelta);
        break;
      }
      case "server.warning": {
        this.notify({ type: "server.warning", warning: params });
        break;
      }
    }
  }
}
