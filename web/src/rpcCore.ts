import { retryWhileDraining } from "./hotRetry.ts";
import { type AuthProbeResult, probeAuthSession } from "./rpc/auth.ts";
import { type AssembledBaseline, BaselineAssembler, IncompleteBaselineError } from "./rpc/baseline.ts";
import {
  canonicalJson,
  DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES,
  decompressGzipFrame,
  RPC_SUBPROTOCOL,
  RpcError,
  RpcUnconfirmedError,
  supportsGzipDecompression,
} from "./rpc/codec.ts";
import type {
  Cursor,
  DurableEvent,
  InitializeResult,
  LiveBlock,
  LiveBlockDelta,
  SnapshotChunk,
  StreamDelta,
} from "./types.ts";
import { randomUuid } from "./uuid.ts";

export {
  type AuthProbeResult,
  fetchAuthSession,
  logoutSession,
  pairConsume,
  probeAuthSession,
} from "./rpc/auth.ts";
export {
  type AssembledBaseline,
  BaselineAssembler,
} from "./rpc/baseline.ts";
export {
  canonicalJson,
  DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES,
  RPC_SUBPROTOCOL,
  RpcError,
  RpcUnconfirmedError,
  supportsGzipDecompression,
} from "./rpc/codec.ts";
export {
  bootstrapSessionSubscription,
  type CatalogTargets,
  directoryReplyIsCurrent,
  type MessageField,
  readArchivedSession,
  readMessageContent,
  readOlderTimeline,
  readSessionEventsNewestFirst,
  readSessionEventsSince,
  readToolContent,
  refreshProviderCatalog,
  SESSION_DIRECTORY_LIMIT,
  type SessionDirectory,
} from "./rpc/history.ts";
export {
  type ComposerSendParams,
  interruptTurn,
  isTransientDisconnectError,
  SEND_RETRY_MAX_MS,
  type SendRetryOptions,
  sendComposerDraft,
} from "./rpc/turn.ts";

export interface WsLike {
  readyState: number;
  binaryType?: string;
  send(data: string): void;
  close(code?: number, reason?: string): void;
  // biome-ignore lint/suspicious/noExplicitAny: browser and test sockets share no event type
  addEventListener(type: string, listener: (ev: any) => void): void;
  // biome-ignore lint/suspicious/noExplicitAny: browser and test sockets share no event type
  removeEventListener?(type: string, listener: (ev: any) => void): void;
}

export type WsConstructor = new (url: string, protocols?: string | string[]) => WsLike;

export type RpcNotification =
  | { type: "baseline.commit"; baseline: AssembledBaseline; logEpoch: string }
  | { type: "resume.synced"; subscriptionKey: string; gseq: string; logEpoch: string }
  | { type: "watermark"; subscriptionKey: string; gseq: string; logEpoch: string }
  | { type: "event"; event: DurableEvent }
  | { type: "stream.snapshot"; block: LiveBlock }
  | { type: "stream.delta"; delta: StreamDelta }
  | { type: "server.warning"; warning: Record<string, unknown> };

export interface RpcClientOptions {
  url: string;
  WebSocketImpl?: WsConstructor;
  clientInstanceId?: string;
  reconnectDelayMs?: number;
  maxReconnectDelayMs?: number;
  requestTimeoutMs?: number;
  onStatusChange?: (status: "disconnected" | "connecting" | "connected" | "error", detail?: string) => void;
  onInitialized?: (init: InitializeResult) => void;
  onReconnect?: () => Promise<void>;
  onRecoveryPaused?: () => void;
  onNotification?: (note: RpcNotification) => void;
  onCapabilityUnsupported?: (method: string, err: RpcError) => void;
  /** 握手失败后的会话探测；默认请求 /auth/session / Session probe used when the handshake never opens. */
  authProbe?: () => Promise<AuthProbeResult>;
}

const DEFAULT_REQUEST_TIMEOUT_MS = 30_000;
/** How long an open connection may stay silent after a small request before it counts as dead. */
const SILENCE_LIMIT_MS = 10_000;

interface PendingRequest {
  method: string;
  resolve: (value: unknown) => void;
  reject: (err: unknown) => void;
}

export class HarnessRpcClient {
  private readonly url: string;
  private readonly WsImpl: WsConstructor;
  private readonly clientInstanceId: string;
  private readonly baseReconnectMs: number;
  private readonly maxReconnectMs: number;
  private readonly opts: RpcClientOptions;
  private readonly authProbe: () => Promise<AuthProbeResult>;
  private sessionProbe: Promise<void> | null = null;

  private ws: WsLike | null = null;
  private frameQueue: Promise<void> = Promise.resolve();
  private pendingFrames = 0;
  private connecting: Promise<InitializeResult> | null = null;
  private reqSeq = 0;
  private pending = new Map<string, PendingRequest>();
  private inFlightMutations = new Map<string, Promise<unknown>>();
  private assembler = new BaselineAssembler();
  private partialBaselineEpoch: string | undefined;
  // Wire bases belong to the subscription, not the UI projection. E.g. a late
  // run.finished may clear the displayed live blocks while the next run streams.
  private liveBases = new Map<string, LiveBlock>();
  private liveResyncPending = false;

  private manualClose = false;
  private reconnectAttempts = 0;
  // A successful handshake does not prove a corrupt replay can be consumed.
  private replayFailures = 0;
  private compactBaseline = true;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private framesReceived = 0;
  private silenceTimer: ReturnType<typeof setTimeout> | undefined;
  /** The close handling of the current socket. A dead connection never reports its own end. */
  private endConnection: (ev: { code?: number; reason?: string }) => void = () => {};
  private activeSubscribeMode: "baseline" | "resume" = "baseline";
  private subscribePhase: "idle" | "baseline_pending" | "resume_pending" | "live" = "idle";
  private subscribedSessions: string[] = [];
  private includeGlobal = true;
  private timelineTarget: string | null = null;
  private timelineInFlight: Promise<void> | null = null;
  private timelineBaselineRequested = false;
  private timelineSync?: { resolve: () => void; reject: (error: Error) => void };

  public initResult: InitializeResult | null = null;
  public appliedCursor: Cursor | null = null;
  public unsupportedMethods = new Set<string>();

  constructor(opts: RpcClientOptions) {
    this.opts = opts;
    this.url = opts.url;
    this.WsImpl = opts.WebSocketImpl ?? (globalThis.WebSocket as unknown as WsConstructor);
    this.clientInstanceId = opts.clientInstanceId ?? randomUuid();
    this.baseReconnectMs = opts.reconnectDelayMs ?? 1000;
    this.maxReconnectMs = opts.maxReconnectDelayMs ?? 15000;
    this.authProbe = opts.authProbe ?? (() => probeAuthSession());
  }

  get isConnected(): boolean {
    return this.ws !== null && this.ws.readyState === 1 && this.initResult !== null;
  }

  get isManuallyDisconnected(): boolean {
    return this.manualClose;
  }

  connect(): Promise<InitializeResult> {
    if (this.isConnected) return Promise.resolve(this.initResult!);
    if (this.connecting) return this.connecting;
    const promise = this.openConnection();
    this.connecting = promise;
    void promise
      .finally(() => {
        if (this.connecting === promise) this.connecting = null;
      })
      .catch(() => {});
    return promise;
  }

  private openConnection(): Promise<InitializeResult> {
    if (this.ws) this.disconnect();
    if (this.manualClose) this.replayFailures = 0;
    this.manualClose = false;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.opts.onStatusChange?.("connecting");

    return new Promise<InitializeResult>((resolve, reject) => {
      let settled = false;
      // 握手是否真的打开过：没打开就 close 通常是升级阶段被 401 拒绝
      // Whether the socket ever opened: a close before open is usually an upgrade-stage 401.
      let opened = false;
      const ws = new this.WsImpl(this.url, [RPC_SUBPROTOCOL]);
      try {
        ws.binaryType = "arraybuffer";
      } catch {
        // Ignore if mock or wrapper does not expose binaryType.
      }
      this.ws = ws;
      this.frameQueue = Promise.resolve();
      this.pendingFrames = 0;
      let decodeFailed = false;

      const onOpen = () => {
        if (this.ws !== ws) return;
        opened = true;
        const features = [
          "ephemeral_blocks_v1",
          "live_block_delta_v1",
          "timeline_window_v1",
          "baseline_resume_v1",
          ...(this.compactBaseline ? ["baseline_compact_v1"] : []),
          ...(supportsGzipDecompression() ? ["baseline_gzip_v1"] : []),
          "skeletal_tower_v1",
          "tier_matrix_v1",
          "feature_flags_v1",
        ];
        this.call<InitializeResult>("initialize", {
          client: { name: "web", version: "0.2.4" },
          protocol: { major: 1, min_minor: 0, max_minor: 0 },
          features,
          client_instance_id: this.clientInstanceId,
        })
          .then((res) => {
            if (this.ws !== ws) return;
            this.initResult = res;
            this.unsupportedMethods.clear();
            this.reconnectAttempts = 0;
            this.opts.onStatusChange?.("connected");
            this.opts.onInitialized?.(res);
            settled = true;
            resolve(res);
          })
          .catch((err) => {
            if (this.ws !== ws) {
              if (!settled) {
                settled = true;
                reject(err);
              }
              return;
            }
            this.opts.onStatusChange?.("error", err instanceof Error ? err.message : String(err));
            if (!settled) {
              settled = true;
              reject(err);
            }
            try {
              ws.close(4003, "initialize failed");
            } catch {
              // ignore
            }
          });
      };

      const onMessage = (ev: { data: unknown }) => {
        if (this.ws !== ws || decodeFailed) return;
        this.framesReceived++;
        const data = ev.data;
        if (typeof data === "string" && this.pendingFrames === 0) {
          try {
            this.handleRawMessage(data);
          } catch (err) {
            decodeFailed = true;
            this.handleFrameDecodeError(ws, err);
          }
          return;
        }
        this.pendingFrames += 1;
        this.frameQueue = this.frameQueue
          .then(async () => {
            if (this.ws !== ws || decodeFailed) return;
            const text =
              typeof data === "string" ? data : await decompressGzipFrame(data, this.maxDecompressedFrameBytes());
            if (this.ws !== ws || decodeFailed) return;
            this.handleRawMessage(text);
          })
          .catch((err) => {
            if (this.ws !== ws || decodeFailed) return;
            decodeFailed = true;
            this.handleFrameDecodeError(ws, err);
          })
          .finally(() => {
            if (this.ws === ws) this.pendingFrames -= 1;
          });
      };

      const onError = () => {
        if (this.ws !== ws) return;
        this.opts.onStatusChange?.("error", "WebSocket error");
      };

      const onClose = (ev: { code?: number; reason?: string }) => {
        if (this.ws !== ws) {
          if (!settled) {
            settled = true;
            reject(new Error("Connection replaced"));
          }
          return;
        }
        if (ev?.code === 4401) this.discardPartialBaseline();
        else if (this.subscribePhase === "baseline_pending") {
          const init = this.initResult;
          if (init?.capabilities.baseline_resume_v1 && this.assembler.retainCheckpoint())
            this.partialBaselineEpoch = init.log_epoch;
          else this.discardPartialBaseline();
        }
        // While idle (handshake/catalog bootstrap), keep the previous checkpoint for the next retry.
        this.liveBases.clear();
        this.subscribePhase = "idle";
        this.timelineSync?.reject(new Error("WebSocket closed during subscription"));
        this.initResult = null;
        for (const [, p] of this.pending) {
          p.reject(new RpcUnconfirmedError(p.method, `WebSocket closed (${ev?.code ?? 1006})`));
        }
        this.pending.clear();
        this.stopSilenceTimer();
        this.ws = null;
        this.opts.onStatusChange?.("disconnected", ev?.reason);
        if (!settled) {
          settled = true;
          reject(new Error(`WebSocket closed before initialize (${ev?.code ?? 1006})`));
        }
        // 4401 = 设备被撤销 / Token 过期：不重连，并通知界面回到配对态。
        // 4401 means revoked or expired: never reconnect, and tell the UI to return to pairing.
        if (ev?.code === 4401) {
          this.emitSessionRevoked();
        } else if (!this.manualClose && this.replayFailures >= 3) {
          this.manualClose = true;
          this.discardPartialBaseline();
          this.opts.onRecoveryPaused?.();
        } else if (!this.manualClose) {
          // 浏览器不暴露握手阶段的 HTTP 状态：没打开就失败时探一次 /auth/session
          // Browsers hide the upgrade status: probe /auth/session when the socket never opened.
          if (!opened) {
            this.probeAndMaybeReconnect();
          } else {
            this.scheduleReconnect();
          }
        }
      };

      ws.addEventListener("open", onOpen);
      ws.addEventListener("message", onMessage);
      ws.addEventListener("error", onError);
      ws.addEventListener("close", onClose);
      this.endConnection = onClose;
    });
  }

  disconnect(): void {
    this.manualClose = true;
    this.connecting = null;
    this.frameQueue = Promise.resolve();
    this.pendingFrames = 0;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.stopSilenceTimer();
    this.discardPartialBaseline();
    this.subscribePhase = "idle";
    this.timelineSync?.reject(new Error("Connection disconnected"));
    for (const pending of this.pending.values())
      pending.reject(new RpcUnconfirmedError(pending.method, "Connection disconnected"));
    this.pending.clear();
    this.inFlightMutations.clear();
    this.liveBases.clear();
    if (this.ws) {
      try {
        this.ws.close(1000, "client disconnect");
      } catch {
        // ignore
      }
      this.ws = null;
    }
    this.initResult = null;
    this.opts.onStatusChange?.("disconnected");
  }

  private emitSessionRevoked(): void {
    this.discardPartialBaseline();
    this.appliedCursor = null;
    this.opts.onNotification?.({
      type: "server.warning",
      warning: { code: "SESSION_REVOKED" },
    });
  }

  /** 握手失败后探测会话：401/403 停重连回配对，网络错误继续退避。
   *  Probe the session after a failed handshake: 401/403 stops retries, network errors keep backing off. */
  private probeAndMaybeReconnect(): void {
    if (this.sessionProbe || this.manualClose) return;
    this.sessionProbe = this.authProbe()
      .catch((): AuthProbeResult => "unknown")
      .then((state) => {
        this.sessionProbe = null;
        if (this.manualClose) return;
        if (state === "invalid") {
          this.manualClose = true;
          this.initResult = null;
          this.emitSessionRevoked();
          return;
        }
        this.scheduleReconnect();
      });
  }

  private scheduleReconnect(): void {
    if (this.reconnectTimer || this.manualClose) return;
    const delay = Math.min(this.baseReconnectMs * 2 ** this.reconnectAttempts, this.maxReconnectMs);
    this.reconnectAttempts += 1;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      this.reconnect();
    }, delay);
  }

  private reconnect(): void {
    this.connect()
      .then(async () => {
        if (this.opts.onReconnect) return this.opts.onReconnect();
        if (this.subscribedSessions.length > 0 || this.includeGlobal) {
          await this.subscribe(this.subscribedSessions, this.includeGlobal);
        }
        return undefined;
      })
      .catch(() => {
        // scheduleReconnect will trigger on close if needed
      });
  }

  /** The network or the page is back: reconnect without waiting, or ask an open connection for a sign of life. */
  wake(): void {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
      this.reconnectAttempts = 0;
      this.reconnect();
      return;
    }
    const ws = this.ws;
    if (!ws || !this.isConnected || this.silenceTimer) return;
    const frames = this.framesReceived;
    const earlier = [...this.pending.keys()];
    this.call("session.list", { limit: 1 }).catch(() => {});
    this.silenceTimer = setTimeout(() => {
      this.silenceTimer = undefined;
      if (this.framesReceived !== frames) return;
      // The server handles writes one after the other, so an earlier request that still runs explains the silence.
      if (earlier.some((id) => this.pending.has(id))) return;
      try {
        ws.close(4000, "no answer");
      } catch {
        // already closing
      }
      this.endConnection({ code: 1006, reason: "no answer" });
    }, SILENCE_LIMIT_MS);
  }

  private stopSilenceTimer(): void {
    clearTimeout(this.silenceTimer);
    this.silenceTimer = undefined;
  }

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
      while (this.isConnected) {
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

  getSubscribedSessions(): string[] {
    return [...this.subscribedSessions];
  }

  private discardPartialBaseline(): void {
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
      this.initResult?.capabilities.baseline_resume_v1 &&
      this.partialBaselineEpoch === this.initResult.log_epoch
        ? this.assembler.retainCheckpoint()
        : undefined;
    this.subscribedSessions = sessions;
    this.includeGlobal = includeGlobal;
    if (!checkpoint) this.discardPartialBaseline();

    const canResume =
      !checkpoint &&
      this.appliedCursor !== null &&
      this.initResult !== null &&
      this.appliedCursor.log_epoch === this.initResult.log_epoch;

    if (canResume && this.appliedCursor) {
      this.activeSubscribeMode = "resume";
      this.subscribePhase = "resume_pending";
      try {
        return await this.call("event.subscribe", {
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
    const params = { session_ids: this.subscribedSessions, include_global: includeGlobal, mode: "baseline" };
    if (checkpoint) {
      try {
        return await this.call("event.subscribe", { ...params, baseline_checkpoint: checkpoint });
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
      return await this.call("event.subscribe", params);
    } catch (err) {
      // 被拒时复位，避免阶段卡在 baseline_pending 使游标永不前进。
      // Reset on rejection so the phase never sticks at baseline_pending.
      this.subscribePhase = "idle";
      throw err;
    }
  }

  /** 移除已删除会话的本地订阅记录 / Drop deleted sessions from tracked subscription state. */
  removeSessions(ids: string[]): void {
    const dropSet = new Set(ids);

    this.subscribedSessions = this.subscribedSessions.filter((id) => !dropSet.has(id));
  }

  listModels(providerId?: string, includeDisabled = false) {
    return this.call<import("./types.ts").ModelListResponse>("model.list", {
      provider_id: providerId,
      include_disabled: includeDisabled,
    });
  }
  setModelEnabled(providerId: string, modelId: string, enabled: boolean) {
    return this.call("model.set_enabled", { provider_id: providerId, model_id: modelId, enabled });
  }
  setProviderContextWindow(providerId: string, contextWindow: number | null) {
    return this.call("provider.set_context_window", { provider_id: providerId, context_window: contextWindow });
  }
  setModelContextWindow(providerId: string, modelId: string, contextWindow: number | null) {
    return this.call("model.set_enabled", {
      provider_id: providerId,
      model_id: modelId,
      override: { context_window: contextWindow },
    });
  }
  setModelMaxOutput(providerId: string, modelId: string, maxOutputTokens: number | null) {
    return this.call("model.set_enabled", {
      provider_id: providerId,
      model_id: modelId,
      override: { max_output_tokens: maxOutputTokens },
    });
  }
  deleteProvider(providerId: string, force = false) {
    return this.call<import("./types.ts").ProviderDeleteResult>("provider.delete", { provider_id: providerId, force });
  }
  deleteDecisionKey(keyId: string) {
    return this.call("decision.key.delete", { key_id: keyId });
  }
  usage(sessionId: string) {
    return this.call<import("./types.ts").UsageResult>("usage.get", { session_id: sessionId });
  }
  call<T = unknown>(method: string, params: Record<string, unknown> = {}): Promise<T> {
    if (this.ws?.readyState !== 1) {
      return Promise.reject(new Error("WebSocket is not open"));
    }
    const id = `req-${++this.reqSeq}`;
    const payload = JSON.stringify({
      jsonrpc: "2.0",
      id,
      method,
      params,
    });
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new RpcUnconfirmedError(method, `${method}: request deadline exceeded`));
      }, this.opts.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS);
      this.pending.set(id, {
        method,
        resolve: (value) => {
          clearTimeout(timer);
          resolve(value as T);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        },
      });
      try {
        this.ws!.send(payload);
      } catch (err) {
        this.pending.delete(id);
        clearTimeout(timer);
        reject(err);
      }
    });
  }

  mutate<T = unknown>(
    method: string,
    businessParams: Record<string, unknown>,
    options?: { dedupeKey?: string; commandId?: string; retryDraining?: boolean },
  ): Promise<T> {
    const dedupeKey = options?.dedupeKey ?? `${method}:${canonicalJson(businessParams)}`;
    const existing = this.inFlightMutations.get(dedupeKey);
    if (existing) {
      return existing as Promise<T>;
    }
    const commandId = options?.commandId ?? randomUuid();
    const params = {
      ...businessParams,
      command: {
        id: commandId,
        created_at_ms: Date.now(),
      },
    };
    // Same command id on every retry, so the server replays an already-accepted command.
    const issue =
      options?.retryDraining === false
        ? this.call<T>(method, params)
        : retryWhileDraining(() => this.call<T>(method, params));
    const promise = issue.finally(() => {
      if (this.inFlightMutations.get(dedupeKey) === promise) this.inFlightMutations.delete(dedupeKey);
    });
    this.inFlightMutations.set(dedupeKey, promise);
    return promise;
  }

  private maxDecompressedFrameBytes(): number {
    const limit = this.initResult?.limits?.max_frame_bytes;
    return typeof limit === "number" && Number.isFinite(limit) && limit > 0
      ? limit
      : DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES;
  }

  private handleFrameDecodeError(ws: WsLike, err: unknown): void {
    if (this.ws !== ws) return;
    if (err instanceof IncompleteBaselineError) {
      // A checkpoint cannot repair missing earlier parts. Retry with whole bodies.
      this.discardPartialBaseline();
      this.appliedCursor = null;
      this.compactBaseline = false;
    }
    this.replayFailures++;
    const detail = err instanceof Error ? err.message : String(err);
    this.opts.onStatusChange?.("error", detail);
    try {
      ws.close(4002, "frame decode error");
    } catch {
      try {
        ws.close();
      } catch {
        // ignore
      }
    }
  }

  handleRawMessage(raw: string): void {
    // biome-ignore lint/suspicious/noExplicitAny: a JSON-RPC frame before validation
    let msg: any;
    try {
      msg = JSON.parse(raw);
    } catch {
      return;
    }
    if (msg && typeof msg === "object" && "id" in msg && msg.id !== null) {
      const req = this.pending.get(String(msg.id));
      if (!req) return;
      this.pending.delete(String(msg.id));
      if ("error" in msg && msg.error) {
        const code = Number(msg.error.code ?? -32603);
        const codeName = String(msg.error.data?.code_name ?? msg.error.message ?? "INTERNAL_ERROR");
        const err = new RpcError(code, codeName, req.method, msg.error.message);
        if (err.isCapabilityUnsupported) {
          this.unsupportedMethods.add(req.method);
          this.opts.onCapabilityUnsupported?.(req.method, err);
        }
        req.reject(err);
      } else {
        if (req.method === "event.subscribe") this.liveBases.clear();
        req.resolve(msg.result);
      }
      return;
    }

    if (msg && typeof msg === "object" && typeof msg.method === "string") {
      this.handleNotification(msg.method, msg.params ?? {});
    }
  }

  private rememberLive(block: LiveBlock): void {
    if (this.initResult?.capabilities.live_block_delta_v1) {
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
        this.isConnected &&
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
    this.opts.onNotification?.({ type: "stream.snapshot", block });
  }

  /** The reducer receives the exact resume point we will publish, including
   * the old point during partial resume. A thrown dispatch never acknowledges. */
  private deliverTimeline(note: RpcNotification, cursor: Cursor | null): void {
    this.opts.onNotification?.(note);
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
  private handleNotification(method: string, params: any): void {
    const logEpoch = this.initResult?.log_epoch ?? this.appliedCursor?.log_epoch ?? "";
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
          BigInt(evt.gseq) > BigInt(this.appliedCursor.gseq);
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
        this.opts.onNotification?.({ type: "stream.snapshot", block });
        break;
      }
      case "stream.delta": {
        if (typeof params.base_rev === "string") {
          this.applyLiveDelta(params as LiveBlockDelta);
        } else {
          this.opts.onNotification?.({ type: "stream.delta", delta: params as StreamDelta });
        }
        break;
      }
      case "server.warning": {
        this.opts.onNotification?.({ type: "server.warning", warning: params });
        break;
      }
    }
  }
}
