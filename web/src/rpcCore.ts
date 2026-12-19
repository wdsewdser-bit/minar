import type { ProviderStatus } from "./providerCore.ts";
import {HotDrainingError,isDrainingStatus,retryWhileDraining} from "./hotRetry.ts";
import { randomUuid } from "./uuid.ts";
import type {
  AuthSessionInfo,
  Cursor,
  DurableEvent,
  InitializeResult,
  LiveBlock,
  LiveBlockDelta,
  SnapshotChunk,
  ModelPoolItem,
  TierBindingInfo,
  SessionDirectoryItem,
  WorkspaceInfo,
  StreamDelta,
} from "./types.ts";

export const RPC_SUBPROTOCOL = "harness.rpc.v1";

export class RpcError extends Error {
  readonly code: number;
  readonly codeName: string;
  readonly method: string;

  constructor(code: number, codeName: string, method: string, message?: string) {
    super(message ?? `${method}: ${codeName} (${code})`);
    this.name = "RpcError";
    this.code = code;
    this.codeName = codeName;
    this.method = method;
  }

  get isCapabilityUnsupported(): boolean {
    return this.code === -32007 || this.codeName === "CAPABILITY_UNSUPPORTED";
  }
}

export function canonicalJson(value: unknown): string {
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value);
  }
  if (Array.isArray(value)) {
    return "[" + value.map(canonicalJson).join(",") + "]";
  }
  const obj = value as Record<string, unknown>;
  const keys = Object.keys(obj).sort();
  return (
    "{" +
    keys
      .filter((k) => obj[k] !== undefined)
      .map((k) => JSON.stringify(k) + ":" + canonicalJson(obj[k]))
      .join(",") +
    "}"
  );
}

export interface AssembledBaseline {
  subscriptionKey: string;
  cutGseq: string;
  timeline: DurableEvent[];
  liveBlocks: LiveBlock[];
  /** Requested session streams, including streams with no events in this cut. */
  sessionIds?: readonly string[];
  historyBeforeSeq?: string;
}

class IncompleteBaselineError extends Error {}

/** Restore canonical final bodies without losing the original interleaved part layout. */
function restoreBaselineBodies(events: DurableEvent[]): DurableEvent[] {
  if (!events.some(event => event.type === "message.finalized" && event.data.baseline_from_parts)) return events;
  const parts = new Map<string, { gseq: string; text: string }[]>();
  return events.map(event => {
    const data = event.data;
    const key = (kind: unknown) => JSON.stringify([event.stream_id, data.message_id, kind]);
    if (event.type === "message.part" && (data.kind === "text" || data.kind === "reasoning") && typeof data.text === "string") {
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
        const start = rows?.findIndex(row => row.gseq === first) ?? -1;
        if (!rows || start < 0) throw new IncompleteBaselineError("Missing baseline message parts");
        rest[field] = rows.slice(start).map(row => row.text).join("");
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

export const DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES = 1024 * 1024;

export function supportsGzipDecompression(): boolean {
  if (typeof globalThis.DecompressionStream !== "function" || typeof globalThis.TextDecoder !== "function") {
    return false;
  }
  try {
    new globalThis.DecompressionStream("gzip");
    return true;
  } catch {
    return false;
  }
}

async function toUint8Array(data: unknown): Promise<Uint8Array> {
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }
  if (data && typeof (data as { arrayBuffer?: () => Promise<ArrayBuffer> }).arrayBuffer === "function") {
    return new Uint8Array(await (data as { arrayBuffer: () => Promise<ArrayBuffer> }).arrayBuffer());
  }
  throw new Error("Unsupported binary WebSocket frame payload");
}

async function decompressGzipFrame(data: unknown, maxBytes: number): Promise<string> {
  if (!supportsGzipDecompression()) {
    throw new Error("DecompressionStream(gzip) is not supported");
  }
  const bytes = await toUint8Array(data);
  const ds = new globalThis.DecompressionStream("gzip");
  const writer = ds.writable.getWriter();
  const readAll = async (): Promise<Uint8Array> => {
    const reader = ds.readable.getReader();
    const chunks: Uint8Array[] = [];
    let total = 0;
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        total += value.byteLength;
        if (total > maxBytes) {
          await reader.cancel("Decompressed frame exceeds size limit").catch(() => {});
          throw new Error(`Decompressed frame exceeds limit (${total} > ${maxBytes})`);
        }
        chunks.push(value);
      }
    } finally {
      reader.releaseLock();
    }
    const out = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      out.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return out;
  };
  const readPromise = readAll();
  const writePromise = (async () => {
    await writer.write(bytes as unknown as BufferSource);
    await writer.close();
  })();
  writePromise.catch(() => {});
  const decompressed = await readPromise;
  await writePromise;
  return new TextDecoder("utf-8", { fatal: true }).decode(decompressed);
}

export interface WsLike {
  readyState: number;
  binaryType?: string;
  send(data: string): void;
  close(code?: number, reason?: string): void;
  addEventListener(type: string, listener: (ev: any) => void): void;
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

export type AuthProbeResult = "valid" | "invalid" | "unknown";

/** 请求一次 /auth/session：401/403 说明设备已被撤销或过期，其它失败按网络问题处理。
 *  Ask /auth/session once: 401/403 means the device was revoked or expired, anything else is a network problem. */
export async function probeAuthSession(baseUrl = ""): Promise<AuthProbeResult> {
  if (typeof fetch !== "function") return "unknown";
  try {
    const res = await fetch(`${baseUrl}/auth/session`, {
      method: "GET",
      credentials: "same-origin",
      cache: "no-store",
    });
    if (res.status === 401 || res.status === 403) return "invalid";
    if (res.ok) return "valid";
    return "unknown";
  } catch {
    return "unknown";
  }
}

/** The request was queued on the socket, but no reply confirmed the result. */
export class RpcUnconfirmedError extends Error {
  readonly method: string;

  constructor(method: string, detail: string) {
    super(detail);
    this.name = "RpcUnconfirmedError";
    this.method = method;
  }
}

const DEFAULT_REQUEST_TIMEOUT_MS = 30_000;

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
    const promise=this.openConnection();
    this.connecting=promise;
    void promise.finally(()=>{if(this.connecting===promise)this.connecting=null;}).catch(()=>{});
    return promise;
  }

  private openConnection(): Promise<InitializeResult> {
    if(this.ws) this.disconnect();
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
        if(this.ws!==ws)return;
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
            if(this.ws!==ws)return;
            this.initResult = res;
            this.reconnectAttempts = 0;
            this.opts.onStatusChange?.("connected");
            this.opts.onInitialized?.(res);
            settled = true;
            resolve(res);
          })
          .catch((err) => {
            if(this.ws!==ws){if(!settled){settled=true;reject(err);}return;}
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
            const text = typeof data === "string"
              ? data
              : await decompressGzipFrame(data, this.maxDecompressedFrameBytes());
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
        if(this.ws!==ws)return;
        this.opts.onStatusChange?.("error", "WebSocket error");
      };

      const onClose = (ev: { code?: number; reason?: string }) => {
        if(this.ws!==ws){if(!settled){settled=true;reject(new Error("Connection replaced"));}return;}
        if (ev?.code === 4401) this.discardPartialBaseline();
        else if (this.subscribePhase === "baseline_pending") {
          const init = this.initResult;
          if (init?.capabilities.baseline_resume_v1 && this.assembler.retainCheckpoint()) this.partialBaselineEpoch = init.log_epoch;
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
    this.discardPartialBaseline();
    this.subscribePhase = "idle";
    this.timelineSync?.reject(new Error("Connection disconnected"));
    for (const pending of this.pending.values()) pending.reject(new RpcUnconfirmedError(pending.method, "Connection disconnected"));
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
    const delay = Math.min(
      this.baseReconnectMs * Math.pow(2, this.reconnectAttempts),
      this.maxReconnectMs,
    );
    this.reconnectAttempts += 1;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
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
    }, delay);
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
        const same = target === null ? this.subscribedSessions.length === 0
          : this.subscribedSessions.length === 1 && this.subscribedSessions[0] === target;
        const force = this.timelineBaselineRequested;
        this.timelineBaselineRequested = false;
        if (same && this.subscribePhase === "live" && !force) return;
        if (!same || force) {
          this.appliedCursor = null;
          this.discardPartialBaseline();
        }
        const synced = new Promise<void>((resolve, reject) => { this.timelineSync = { resolve, reject }; });
        try {
          await Promise.all([this.subscribe(target ? [target] : [], true), synced]);
        } finally {
          this.timelineSync = undefined;
        }
        if (target === this.timelineTarget && !this.timelineBaselineRequested) return;
      }
    };
    // Set the in-flight marker before a synchronous WebSocket callback can reenter.
    this.timelineInFlight = Promise.resolve().then(run).finally(() => { this.timelineInFlight = null; });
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
    const same = this.includeGlobal === includeGlobal && sessions.length === this.subscribedSessions.length &&
      sessions.every((id, index) => this.subscribedSessions[index] === id);
    const checkpoint = same && this.initResult?.capabilities.baseline_resume_v1 &&
      this.partialBaselineEpoch === this.initResult.log_epoch ? this.assembler.retainCheckpoint() : undefined;
    this.subscribedSessions = sessions;
    this.includeGlobal = includeGlobal;
    if (!checkpoint) this.discardPartialBaseline();

    const canResume =
      !checkpoint && this.appliedCursor !== null &&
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
          (err.codeName === "CURSOR_EXPIRED" ||
            err.codeName === "RESET_REQUIRED" ||
            err.codeName === "CURSOR_AHEAD")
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
        if (!(err instanceof RpcError) || !["RESET_REQUIRED", "CURSOR_EXPIRED", "CURSOR_AHEAD"].includes(err.codeName)) {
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

  listModels(providerId?:string,includeDisabled=false) {return this.call<import("./types.ts").ModelListResponse>("model.list",{provider_id:providerId,include_disabled:includeDisabled});}
  setModelEnabled(providerId:string,modelId:string,enabled:boolean) {return this.call("model.set_enabled",{provider_id:providerId,model_id:modelId,enabled});}
  setProviderContextWindow(providerId:string,contextWindow:number|null) {return this.call("provider.set_context_window",{provider_id:providerId,context_window:contextWindow});}
  setModelContextWindow(providerId:string,modelId:string,contextWindow:number|null) {return this.call("model.set_enabled",{provider_id:providerId,model_id:modelId,override:{context_window:contextWindow}});}
  setModelMaxOutput(providerId:string,modelId:string,maxOutputTokens:number|null) {return this.call("model.set_enabled",{provider_id:providerId,model_id:modelId,override:{max_output_tokens:maxOutputTokens}});}
  deleteProvider(providerId:string,force=false) {return this.call<import("./types.ts").ProviderDeleteResult>("provider.delete",{provider_id:providerId,force});}
  deleteDecisionKey(keyId:string) {return this.call("decision.key.delete",{key_id:keyId});}
  usage(sessionId:string) {return this.call<import("./types.ts").UsageResult>("usage.get",{session_id:sessionId});}
  call<T = unknown>(method: string, params: Record<string, unknown> = {}): Promise<T> {
    if (!this.ws || this.ws.readyState !== 1) {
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
        resolve: value => { clearTimeout(timer); resolve(value as T); },
        reject: err => { clearTimeout(timer); reject(err); },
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
    const issue = options?.retryDraining === false ? this.call<T>(method, params) : retryWhileDraining(() => this.call<T>(method, params));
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
        const codeName = String(
          msg.error.data?.code_name ?? msg.error.message ?? "INTERNAL_ERROR",
        );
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
      const forwardGap = isCanonical(d.base_rev) && (
        (!prev && d.base_rev !== "0") ||
        (!!prev && prev.session_id === d.session_id && isCanonical(prev.rev) && gt(d.base_rev, prev.rev))
      );
      if (forwardGap && this.isConnected && this.subscribePhase === "live" && this.timelineTarget === d.session_id && !this.liveResyncPending) {
        this.liveResyncPending = true;
        void this.rebaselineTimeline().catch(() => {}).finally(() => { this.liveResyncPending = false; });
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
    this.deliverTimeline({ type: "baseline.commit", baseline, logEpoch }, {
      subscription_key: baseline.subscriptionKey, log_epoch: logEpoch, gseq: baseline.cutGseq,
    });
    for (const block of baseline.liveBlocks) this.rememberLive(block);
    this.subscribePhase = "live";
    this.replayFailures = 0;
    this.timelineSync?.resolve();
  }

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
          this.deliverTimeline({ type: "resume.synced", subscriptionKey: subKey, gseq, logEpoch: epoch },
            { subscription_key: subKey, log_epoch: epoch, gseq });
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
        this.deliverTimeline({ type: "watermark", subscriptionKey: subKey, gseq, logEpoch: epoch },
          { subscription_key: subKey, log_epoch: epoch, gseq });
        this.subscribePhase = "live";
        break;
      }
      case "event": {
        const evt = params as DurableEvent;
        const advance = this.subscribePhase === "live" && this.appliedCursor && evt.gseq &&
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

export async function fetchAuthSession(baseUrl = ""): Promise<AuthSessionInfo | null> {
  const res = await fetch(`${baseUrl}/auth/session`, {
    method: "GET",
    credentials: "same-origin",
  });
  if (res.status === 401 || res.status === 403) {
    return null;
  }
  if (!res.ok) {
    throw new Error(`/auth/session failed: ${res.status}`);
  }
  return (await res.json()) as AuthSessionInfo;
}

export async function pairConsume(
  codeOrToken: string,
  label = "web",
  baseUrl = "",
  local = false,
): Promise<{ device_id: string; scopes: string[]; expires_at_ms?: number | null }> {
  const res = await fetch(`${baseUrl}/auth/${local ? "local" : "pair"}/consume`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(local ? { token: codeOrToken } : {
      code_or_token: codeOrToken,
      label,
      client_kind: "web",
    }),
  });
  if (!res.ok) {
    const body = await res.json().catch(() => null);
    if (body?.error?.message === "MASTER_KEY_LOOPBACK_ONLY") {
      throw new Error("主密钥只能在电脑本机使用，手机请扫电脑上的配对二维码 / Master key is local-only; scan the PC pairing QR on your phone");
    }
    // 不回显服务器正文中的任何令牌 / Never echo arbitrary response bodies or tokens.
    throw new Error(local ? "本机登录链接已过期或已使用，请重启服务或用主密钥登录 / Local link expired or used; restart or use the master key" : res.status===401 ? "配对码无效、已使用或已过期，请在已登录电脑重新生成配对码后重试 / Pair code invalid, used or expired; generate a fresh code on the paired desktop" : `配对失败，请检查网络或服务地址后重试 / Pair failed; check connectivity and server address (${res.status})`);
  }
  return await res.json();
}

export interface SessionDirectory {
  items?: SessionDirectoryItem[];
  workspaces?: WorkspaceInfo[];
  directory_gseq?: string;
}

/**
 * 目录回包是否不早于已应用的那次。几次 session.list 并发时回包可能乱序，
 * 较旧的快照不能整体覆盖工作区列表（会话条目另有逐项的新旧判断）。
 * Whether a directory reply is at least as new as the applied one. Concurrent session.list
 * replies can arrive out of order; an older snapshot must not replace the workspace list.
 */
export function directoryReplyIsCurrent(replyGseq: string | undefined, appliedGseq: string | undefined): boolean {
  if (replyGseq === undefined || appliedGseq === undefined) return true;
  return BigInt(replyGseq) >= BigInt(appliedGseq);
}

type CatalogTargets = {
  onProviders: (providers: ProviderStatus[]) => void;
  onTiers: (tiers: TierBindingInfo[], models: ModelPoolItem[]) => void;
  onCatalogSettled?: (loaded: boolean) => void;
};

type CatalogLane = "providers" | "tiers" | "settled";
const catalogReads = new WeakMap<HarnessRpcClient, {
  next: number;
  applied: Partial<Record<CatalogLane, number>>;
}>();

export async function refreshProviderCatalog(client: HarnessRpcClient, targets: CatalogTargets) {
  const connection = client.initResult;
  let history = catalogReads.get(client);
  if (!history) {
    history = { next: 0, applied: {} };
    catalogReads.set(client, history);
  }
  const current = history, request = ++current.next;
  // Parallel catalog reads may arrive out of order, even on one connection.
  const apply = (lane: CatalogLane, fn: () => void) => {
    if (connection !== client.initResult || request < (current.applied[lane] ?? 0)) return;
    current.applied[lane] = request;
    fn();
  };
  const replies = await Promise.allSettled([
    client.call<{ items: ProviderStatus[] }>("provider.list", {}).then((reply) => {
      apply("providers", () => targets.onProviders(reply.items));
    }),
    client.call<{ tiers: TierBindingInfo[]; available_models: ModelPoolItem[] }>("tier.list", {}).then((reply) => {
      apply("tiers", () => targets.onTiers(reply.tiers, reply.available_models));
    }),
  ]);
  const failure = replies.find(reply => reply.status === "rejected");
  apply("settled", () => targets.onCatalogSettled?.(!failure));
  if (failure) throw failure.reason;
}

/**
 * 目录一次取的会话数，取服务端允许的上限；默认只有 100，超过后旧会话会在列表里消失。
 * Sessions per directory request, the server's maximum; the default of 100 makes older sessions vanish.
 */
export const SESSION_DIRECTORY_LIMIT = 500;

export async function bootstrapSessionSubscription(client: HarnessRpcClient, options: CatalogTargets & {
  applyDirectory: (directory: SessionDirectory) => void;
  activeSession: () => string | null;
  onError?: (err: unknown) => void;
}): Promise<{ count: number; listSupported: boolean }> {
  const connection = client.initResult;
  const report = (err: unknown) => {
    if (connection === client.initResult && !(err instanceof RpcError && err.isCapabilityUnsupported)) options.onError?.(err);
  };
  // Start all reads before subscribing. Only the directory selects the timeline;
  // a slow catalog refresh never hides local sessions or delays replay.
  const directoryRead = client.call<SessionDirectory>("session.list", { limit: SESSION_DIRECTORY_LIMIT })
    .catch(err => { report(err); return undefined; });
  void refreshProviderCatalog(client, options).catch(report);
  const directory = await directoryRead;
  if (connection !== client.initResult) throw new Error("Connection replaced during bootstrap");
  const items = Array.isArray(directory?.items) ? directory.items : [];
  let listSupported = false;
  if (directory) {
    try {
      options.applyDirectory(directory);
      listSupported = true;
    } catch (err) { report(err); }
  }
  const active = options.activeSession();
  const selected = items.find((item) => item.session_id === active);
  const isOpen = (item: SessionDirectoryItem) => item.session_id && !item.archived && item.state !== "archived";
  const timeline = selected ? (isOpen(selected) ? selected.session_id : null) : items.find(isOpen)?.session_id ?? null;
  await client.setTimelineSession(timeline);
  return { count: items.length, listSupported };
}

/** Read one older turn window at a fixed exclusive revision. It commits atomically. */
export async function readOlderTimeline(client: Pick<HarnessRpcClient, "call">, id: string, before: string,
  stillOpen: () => boolean): Promise<{ events: DurableEvent[]; earlier?: string } | undefined> {
  let after = "0";
  let earlier: string | undefined;
  let first = true;
  const events: DurableEvent[] = [];
  while (stillOpen()) {
    const page = await client.call<{ events: DurableEvent[]; next_cursor: string | null; history_before_seq?: string | null }>(
      "session.events", { session_id: id, after_seq: after, before_seq: before, bounded: true, timeline_v1: true,
        ...(first ? { recent: true } : {}) });
    if (!stillOpen()) return;
    if (first) earlier = page.history_before_seq ?? undefined;
    first = false;
    events.push(...page.events);
    if (page.next_cursor == null) return { events, earlier };
    if (BigInt(page.next_cursor) <= BigInt(after) || BigInt(page.next_cursor) >= BigInt(before)) {
      throw new Error("Invalid history cursor");
    }
    after = page.next_cursor;
  }
}

export async function readToolContent(client: Pick<HarnessRpcClient, "call">, sessionId: string, seq: string): Promise<Record<string, unknown>> {
  let offset = 0;
  let text = "";
  for (;;) {
    const chunk = await client.call<{ text: string; next_offset: number | null }>("tool.content", { session_id: sessionId, seq, offset });
    text += chunk.text;
    if (chunk.next_offset === null) return JSON.parse(text);
    if (!Number.isSafeInteger(chunk.next_offset) || chunk.next_offset <= offset) throw new Error("Invalid tool content offset");
    offset = chunk.next_offset;
  }
}

/**
 * Read a session newest-first: the latest window arrives first, older windows are prepended afterwards.
 * 倒序读取：先拿最新一段，再逐段往前补旧内容 / Newest window first, then older windows.
 */
export async function readSessionEventsNewestFirst(
  client: Pick<HarnessRpcClient, "call">,
  id: string,
  stillOpen: () => boolean,
  options: { window?: number; olderWindow?: number; view?: "child"; onPage?: (collected: DurableEvent[]) => void } = {},
): Promise<DurableEvent[]> {
  type Page = { events: DurableEvent[]; through_seq: string; next_cursor: string | null };
  // 首窗小、先出最新内容；投影后事件稀疏，更早的窗口放大以减少往返 / Small first window for the newest content; projected history is sparse, so older windows are wider.
  let span = BigInt(options.window ?? 500);
  const olderSpan = BigInt(options.olderWindow ?? options.window ?? 5000);
  const view = options.view ? { view: options.view } : {};
  const probe = await client.call<Page>("session.events", { session_id: id, after_seq: "0", limit: 1, bounded: true });
  if (!stillOpen()) return [];
  let upper = BigInt(probe.through_seq) + 1n; // exclusive
  let collected: DurableEvent[] = [];
  while (upper > 1n && stillOpen()) {
    const lower = upper - 1n - span > 0n ? upper - 1n - span : 0n; // exclusive
    const chunk: DurableEvent[] = [];
    let after = lower;
    for (;;) {
      const page = await client.call<Page>("session.events",
        { session_id: id, after_seq: after.toString(), before_seq: upper.toString(), limit: 500, bounded: true, ...view });
      if (!stillOpen()) return collected;
      chunk.push(...page.events);
      if (!page.next_cursor) break;
      const next = BigInt(page.next_cursor);
      if (next <= after || next >= upper - 1n) break;
      after = next;
    }
    collected = [...chunk, ...collected];
    options.onPage?.(collected);
    upper = lower + 1n;
    span = olderSpan;
  }
  return collected;
}

/** Incremental read-only event fetch for a session (used by live-updating child session viewer). */
export async function readSessionEventsSince(
  client: HarnessRpcClient,
  id: string,
  afterSeq: string,
  stillOpen: () => boolean,
  options: { limit?: number; view?: "child"; onPage?: (collected: DurableEvent[]) => void } = {},
): Promise<DurableEvent[]> {
  let after = afterSeq;
  const view = options.view ? { view: options.view } : {};
  const collected: DurableEvent[] = [];
  // 服务端单页上限 500；子会话大多是流式增量，逐页 100 条在手机上要几十次往返 / Server caps pages at 500; 100-per-page needs dozens of round trips on phones.
  const limit = options.limit ?? 100;
  while (stillOpen()) {
    const page = await client.call<{ events: DurableEvent[]; through_seq: string; next_cursor: string | null }>(
      "session.events",
      { session_id: id, after_seq: after, limit, bounded: true, ...view },
    );
    if (!stillOpen()) return collected;
    collected.push(...page.events);
    options.onPage?.(collected);
    if (!page.next_cursor || BigInt(page.next_cursor) <= BigInt(after)) {
      return collected;
    }
    after = page.next_cursor;
  }
  return collected;
}

/** Read-only history for an explicitly opened archive, independent of the live subscription cursor. */
export async function readArchivedSession(client: HarnessRpcClient, id: string, stillOpen: () => boolean,
  apply: (events: DurableEvent[]) => void): Promise<void> {
  let after = "0";
  let through: string | undefined;
  const history: DurableEvent[] = [];
  while (stillOpen()) {
    const page = await client.call<{ events: DurableEvent[]; through_seq: string; next_cursor: string | null }>(
      "session.events", { session_id: id, after_seq: after, limit: 100, bounded: true,
        ...(through === undefined ? {} : { before_seq: (BigInt(through) + 1n).toString() }) });
    if (!stillOpen()) return;
    through ??= page.through_seq;
    history.push(...page.events);
    if (!page.next_cursor || BigInt(page.next_cursor) <= BigInt(after) || BigInt(page.next_cursor) >= BigInt(through)) {
      apply(history);
      return;
    }
    after = page.next_cursor;
  }
}

export interface ComposerSendParams {
  session_id: string;
  expected_seq: string;
  text: string;
  attachments?: string[];
  delivery: "queue" | "steer";
  tier_override?: import("./types.ts").Tier;
  model_override?: string;
}

export function isTransientDisconnectError(err: unknown): boolean {
  return err instanceof Error && /WebSocket is not open/i.test(err.message);
}

export async function sendComposerDraft(
  client: HarnessRpcClient,
  params: ComposerSendParams,
  onClear: () => void,
  commandId = randomUuid(),
  retry: SendRetryOptions = {},
): Promise<boolean> {
  const trimmed = params.text.trim();
  if (!trimmed && !params.attachments?.length) return false;
  const started = Date.now();
  const maxMs = retry.maxMs ?? SEND_RETRY_MAX_MS;
  const sleep = retry.sleep ?? ((ms: number) => new Promise<void>((r) => setTimeout(r, ms)));
  for (let attempt = 0; ; attempt++) {
    try {
      await sendTurnOnce(client, params, trimmed, commandId);
      break;
    } catch (err) {
      // Same command id every time: the server replays an already-accepted send.
      const transientClosed = isTransientDisconnectError(err) && !client.isManuallyDisconnected;
      const retryable = (err instanceof RpcError && err.code === -32006) || err instanceof RpcUnconfirmedError || transientClosed;
      const delay = Math.min(500 * 2 ** attempt, 8000);
      if (!retryable || Date.now() - started + delay > maxMs) throw err;
      retry.onWaiting?.();
      await sleep(delay);
    }
  }
  onClear();
  return true;
}

/** Total time a send keeps retrying a hot-deploy drain or lost connection before it fails. */
export const SEND_RETRY_MAX_MS = 120_000;
export interface SendRetryOptions {
  maxMs?: number;
  sleep?: (ms: number) => Promise<void>;
  /** Called before each wait so the UI can show "deploy switching, will send shortly". */
  onWaiting?: () => void;
}

async function sendTurnOnce(
  client: HarnessRpcClient, params: ComposerSendParams, trimmed: string, commandId: string,
): Promise<void> {
  await client.mutate("turn.send", {
    session_id: params.session_id,
    expected_seq: params.expected_seq,
    content: trimmed ? [{ type: "text", text: trimmed }] : [],
    ...(params.attachments?.length ? {attachments:params.attachments} : {}),
    delivery: params.delivery,
    ...(params.tier_override ? {tier_override:params.tier_override} : {}),
    ...(params.model_override ? {model_override:params.model_override} : {}),
  }, { dedupeKey: `turn.send:${commandId}`, commandId, retryDraining: false });
}

// Stop must work without the timeline socket. A lost HTTP reply is retried
// with the same command envelope, never as a second stop.
export function interruptTurn(
  sessionId: string, runId: string, csrfToken: string, send: typeof fetch = fetch,
): Promise<{ status: "requested" | "already_terminal" }> {
  const command = { id: randomUuid(), created_at_ms: Date.now() };
  return retryWhileDraining(() => interruptTurnOnce(sessionId, runId, csrfToken, send, command));
}
async function interruptTurnOnce(
  sessionId: string, runId: string, csrfToken: string, send: typeof fetch,
  command: { id: string; created_at_ms: number },
): Promise<{ status: "requested" | "already_terminal" }> {
  const body = JSON.stringify({
    session_id: sessionId, run_id: runId, reason: "user_stop",
    command,
  });
  for (let attempt = 0; ; attempt++) {
    let response: Response;
    try {
      response = await send("/api/turn/interrupt", {
        method: "POST", credentials: "same-origin", body,
        headers: { "Content-Type": "application/json", "X-Harness-CSRF": csrfToken },
        signal: AbortSignal.timeout(4000),
      });
    } catch (err) {
      if (attempt >= 2) throw err;
      await new Promise(resolve => setTimeout(resolve, 250 * (attempt + 1)));
      continue;
    }
    if (!response.ok) {
      const text = await response.text().catch(() => "");
      if (isDrainingStatus(response.status, text)) throw new HotDrainingError();
      throw new Error("停止请求失败（HTTP " + response.status + "）");
    }
    return await response.json();
  }
}

export async function logoutSession(csrfToken: string, baseUrl = ""): Promise<void> {
  const res = await fetch(`${baseUrl}/auth/logout`, {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/json",
      "X-Harness-CSRF": csrfToken,
    },
    body: "{}",
  });
  if (!res.ok) {
    throw new Error(`/auth/logout failed: ${res.status}`);
  }
}
