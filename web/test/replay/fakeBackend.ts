import type { ProviderStatus } from "../../src/rpc/wire.ts";
import type { DurableEvent, SessionDirectoryItem } from "../../src/types.ts";

/** Every method has its own parameters. */
type Params = Record<string, any>;

/** A server inside the page. It answers the login requests and the RPC socket, so a test can run the real App. */
export class FakeBackend {
  /** The device that the page is signed in as. A scenario can take scopes away before the page starts. */
  device = { id: "device", scopes: ["read", "send", "approve", "manage", "exec"] };
  online = true;
  readonly calls: { method: string; params: Params }[] = [];
  readonly sessions: SessionDirectoryItem[] = [];
  /** What the provider offers. The first model is the one of every tier. */
  models = ["demo-1"];
  /** Answers by method. A promise keeps the page waiting, and an error becomes an RPC error. */
  readonly replies: Record<string, (params: Params) => unknown> = {
    "features.get": () => ({ features: {} }),
    "provider.list": () => ({ items: [this.provider()] }),
    "tier.list": () => ({
      tiers: ["low", "med", "high", "xhigh"].map((tier) => ({
        tier,
        primary: { provider_id: "demo", model_id: this.models[0], default_thinking: "medium" },
      })),
      available_models: this.models.map((model_id) => ({
        provider_id: "demo",
        model_id,
        alias: model_id,
        enabled: true,
        default_thinking: "medium",
        supports_vision: false,
        context_window: 200_000,
        max_output_tokens: 8_000,
      })),
    }),
    "session.list": () => ({ items: this.sessions, directory_gseq: String(this.gseq) }),
    "session.events": ({ session_id, after_seq = "0", before_seq, limit = 500 }) => {
      const timeline = this.timelines.get(session_id) ?? [];
      const wanted = timeline.slice(Number(after_seq), before_seq ? Number(before_seq) - 1 : undefined);
      const events = wanted.slice(0, limit);
      const next_cursor = events.length < wanted.length ? events.at(-1)!.seq : null;
      return { events, through_seq: String(timeline.length), next_cursor };
    },
  };
  private readonly timelines = new Map<string, DurableEvent[]>();
  private readonly sockets = new Set<BackendSocket>();
  private gseq = 0;

  /** A provider as the server describes it. */
  provider(fields: Partial<ProviderStatus> = {}): ProviderStatus {
    return {
      provider_id: "demo",
      kind: "openai",
      base_url: "http://localhost",
      api_key_env: "",
      key_set: true,
      available: true,
      reason: "",
      checked_at_ms: 1,
      models: this.models,
      models_source: "api",
      ...fields,
    };
  }

  addSession(session_id: string, title: string, fields: Partial<SessionDirectoryItem> = {}) {
    this.sessions.unshift({ session_id, title, seq: "0", ...fields });
    return this.emit(session_id, "session.created", { session_id, title, ...fields });
  }

  /** Stores an event and sends it to the pages, as the server does for every event. */
  emit(
    session_id: string,
    type: string,
    data: Record<string, unknown> = {},
    run_id?: string,
    operation_id?: string,
  ): DurableEvent {
    const timeline = this.timelines.get(session_id) ?? [];
    this.timelines.set(session_id, timeline);
    const gseq = String(++this.gseq);
    const seq = String(timeline.length + 1);
    const event: DurableEvent = {
      event_id: `event-${gseq}`,
      stream_id: session_id,
      seq,
      gseq,
      type,
      event_version: 1,
      at_ms: Date.now(),
      ...(run_id ? { run_id } : {}),
      ...(operation_id ? { operation_id } : {}),
      data,
    };
    timeline.push(event);
    const row = this.sessions.find((item) => item.session_id === session_id);
    if (row) Object.assign(row, { seq, last_event_gseq: gseq });
    for (const socket of this.sockets) socket.notify("event", event);
    return event;
  }

  /** Tells every page how far the server is, as it does after events that a page does not get. */
  watermark() {
    for (const socket of this.sockets) socket.notify("subscription.watermark", { gseq: String(this.gseq) });
  }

  /** Closes every connection the way a lost network does. */
  dropConnections() {
    for (const socket of [...this.sockets]) socket.end(1006);
  }

  install() {
    const passOn = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const path = new URL(input instanceof Request ? input.url : String(input), location.href).pathname;
      if (!path.startsWith("/auth/") && path !== "/healthz") return passOn(input, init);
      if (!this.online) throw new TypeError("Failed to fetch");
      return path === "/healthz"
        ? Response.json({})
        : Response.json({ device_id: this.device.id, scopes: this.device.scopes, csrf_token: "csrf" });
    };
    const backend = this;
    Object.assign(window, {
      WebSocket: class extends BackendSocket {
        constructor() {
          super(backend);
        }
      },
      XMLHttpRequest: Upload,
    });
  }

  connected(socket: BackendSocket, open: boolean) {
    if (open) this.sockets.add(socket);
    else this.sockets.delete(socket);
  }

  async handle(socket: BackendSocket, id: string, method: string, params: Params) {
    this.calls.push({ method, params });
    if (method === "initialize") {
      socket.reply(id, {
        server_instance_id: "server",
        protocol: { major: 1, minor: 0 },
        log_epoch: "epoch",
        device: this.device,
        limits: { max_frame_bytes: 1 << 20 },
        capabilities: { methods: Object.keys(this.replies) },
      });
    } else if (method === "event.subscribe") this.subscribe(socket, id, params);
    else {
      try {
        socket.reply(id, await (this.replies[method]?.(params) ?? { items: [] }));
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        socket.fail(id, message);
      }
    }
  }

  private subscribe(socket: BackendSocket, id: string, params: Params) {
    const session: string | undefined = params.session_ids[0];
    const subscription_key = session ?? "global";
    const gseq = String(this.gseq);
    const timeline = session ? (this.timelines.get(session) ?? []) : [];
    socket.reply(id, { subscription_key, mode: params.mode, cut_gseq: gseq });
    if (params.mode === "resume") {
      for (const event of timeline) if (BigInt(event.gseq) > BigInt(params.cursor.gseq)) socket.notify("event", event);
    } else {
      socket.notify("subscription.snapshot", {
        subscription_key,
        cut_gseq: gseq,
        chunk_index: "0",
        complete: true,
        timeline,
        live_blocks: [],
      });
    }
    socket.notify("subscription.synced", { subscription_key, gseq });
  }
}

/** The request that uploads an attachment. Every file is accepted. */
class Upload {
  readonly upload = {};
  status = 0;
  responseText = "";
  onload?: () => void;
  onabort?: () => void;
  private session_id = "";

  open(_method: string, path: string) {
    this.session_id = decodeURIComponent(path.split("/")[3]!);
  }

  setRequestHeader() {}

  send({ name, size, type }: File) {
    const { session_id } = this;
    const blob = { blake3: "hash", bytes: size, media_type: type };
    this.status = 200;
    this.responseText = JSON.stringify({ id: `${session_id}/${name}`, session_id, name, blob });
    queueMicrotask(() => this.onload?.());
  }

  abort() {
    this.onabort?.();
  }
}

class BackendSocket extends EventTarget {
  readyState = 0;
  private readonly backend: FakeBackend;

  constructor(backend: FakeBackend) {
    super();
    this.backend = backend;
    queueMicrotask(() => {
      if (!backend.online) return this.end(1006);
      this.readyState = 1;
      backend.connected(this, true);
      this.dispatchEvent(new Event("open"));
    });
  }

  send(raw: string) {
    const { id, method, params } = JSON.parse(raw);
    queueMicrotask(() => void this.backend.handle(this, id, method, params));
  }

  close(code = 1000) {
    this.end(code);
  }

  end(code: number) {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.backend.connected(this, false);
    this.dispatchEvent(new CloseEvent("close", { code }));
  }

  reply(id: string, result: unknown) {
    this.message({ jsonrpc: "2.0", id, result });
  }

  fail(id: string, code_name: string) {
    this.message({ jsonrpc: "2.0", id, error: { code: -32000, message: code_name, data: { code_name } } });
  }

  notify(method: string, params: unknown) {
    this.message({ jsonrpc: "2.0", method, params });
  }

  private message(frame: unknown) {
    if (this.readyState === 1) this.dispatchEvent(new MessageEvent("message", { data: JSON.stringify(frame) }));
  }
}
