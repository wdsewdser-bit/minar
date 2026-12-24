import { errorText } from "../lib/errors.ts";
import { randomUuid } from "../lib/uuid.ts";
import type { Cursor, DurableEvent, InitializeResult, LiveBlock } from "../types.ts";
import { type AuthProbeResult, probeAuthSession } from "./auth.ts";
import { type AssembledBaseline, IncompleteBaselineError } from "./baseline.ts";
import {
  canonicalJson,
  DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES,
  decompressGzipFrame,
  RPC_SUBPROTOCOL,
  RpcError,
  RpcUnconfirmedError,
  supportsGzipDecompression,
} from "./codec.ts";
import { retryWhileDraining } from "./hotRetry.ts";
import type { RpcArgs, RpcMethod, RpcResult } from "./methods.ts";
import { TimelineFeed } from "./timelineFeed.ts";

declare const __HARNESS_WEB_VERSION__: string;
/** The version of package.json, set by vite.config.ts; node tests load this file without Vite. */
const webVersion = typeof __HARNESS_WEB_VERSION__ === "undefined" ? "dev" : __HARNESS_WEB_VERSION__;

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

  private manualClose = false;
  private reconnectAttempts = 0;
  private compactBaseline = true;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private framesReceived = 0;
  private silenceTimer: ReturnType<typeof setTimeout> | undefined;
  /** The close handling of the current socket. A dead connection never reports its own end. */
  private endConnection: (ev: { code?: number; reason?: string }) => void = () => {};

  /** What this page follows on the server. It outlives a socket, so a reconnect goes on where the last one ended. */
  readonly feed = new TimelineFeed(this, (note) => this.opts.onNotification?.(note));

  public initResult: InitializeResult | null = null;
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

  get appliedCursor(): Cursor | null {
    return this.feed.appliedCursor;
  }

  subscribe(sessionIds: string[], includeGlobal?: boolean) {
    return this.feed.subscribe(sessionIds, includeGlobal);
  }

  setTimelineSession(id: string | null): Promise<void> {
    return this.feed.setTimelineSession(id);
  }

  rebaselineTimeline(): Promise<void> {
    return this.feed.rebaselineTimeline();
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

  private initialize(): Promise<InitializeResult> {
    return this.call("initialize", {
      client: { name: "web", version: webVersion },
      protocol: { major: 1, min_minor: 0, max_minor: 0 },
      features: [
        "ephemeral_blocks_v1",
        "live_block_delta_v1",
        "timeline_window_v1",
        "baseline_resume_v1",
        ...(this.compactBaseline ? ["baseline_compact_v1"] : []),
        ...(supportsGzipDecompression() ? ["baseline_gzip_v1"] : []),
        "skeletal_tower_v1",
        "tier_matrix_v1",
        "feature_flags_v1",
      ],
      client_instance_id: this.clientInstanceId,
    });
  }

  private openConnection(): Promise<InitializeResult> {
    if (this.ws) this.disconnect();
    if (this.manualClose) this.feed.replayFailures = 0;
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
        this.initialize()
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
            this.opts.onStatusChange?.("error", errorText(err));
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
        this.feed.interrupted(ev?.code === 4401);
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
        } else if (!this.manualClose && this.feed.replayFailures >= 3) {
          this.manualClose = true;
          this.feed.discardPartialBaseline();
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
    this.feed.stop();
    for (const pending of this.pending.values())
      pending.reject(new RpcUnconfirmedError(pending.method, "Connection disconnected"));
    this.pending.clear();
    this.inFlightMutations.clear();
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
    this.feed.restart();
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
        return this.feed.resubscribe();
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

  call<M extends RpcMethod>(method: M, ...[params]: RpcArgs<M>): Promise<RpcResult<M>> {
    return this.request(method, params ?? {}) as Promise<RpcResult<M>>;
  }

  private request(method: string, params: object): Promise<unknown> {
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
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new RpcUnconfirmedError(method, `${method}: request deadline exceeded`));
      }, this.opts.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS);
      this.pending.set(id, {
        method,
        resolve: (value) => {
          clearTimeout(timer);
          resolve(value);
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

  /** Sends a command: a repeated one is recognized by its id, so a retry never does it twice. */
  mutate<M extends RpcMethod>(
    method: M,
    businessParams: RpcArgs<M>[0],
    options?: { dedupeKey?: string; commandId?: string; retryDraining?: boolean },
  ): Promise<RpcResult<M>> {
    const dedupeKey = options?.dedupeKey ?? `${method}:${canonicalJson(businessParams)}`;
    const existing = this.inFlightMutations.get(dedupeKey);
    if (existing) {
      return existing as Promise<RpcResult<M>>;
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
        ? this.request(method, params)
        : retryWhileDraining(() => this.request(method, params));
    const promise = issue.finally(() => {
      if (this.inFlightMutations.get(dedupeKey) === promise) this.inFlightMutations.delete(dedupeKey);
    }) as Promise<RpcResult<M>>;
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
      this.feed.restart();
      this.compactBaseline = false;
    }
    this.feed.replayFailures++;
    const detail = errorText(err);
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
        if (req.method === "event.subscribe") this.feed.accepted();
        req.resolve(msg.result);
      }
      return;
    }

    if (msg && typeof msg === "object" && typeof msg.method === "string") {
      this.feed.receive(msg.method, msg.params ?? {});
    }
  }
}
