import type { WsConstructor } from "../../src/rpc/client.ts";

/** A WebSocket that the test drives by hand. */
export class FakeSocket {
  readyState = 0;
  binaryType = "blob";
  readonly sent: string[] = [];
  closedWith: { code: number; reason: string } | undefined;
  /** The network is gone and nobody was told: nothing arrives, and closing is never confirmed. */
  dead = false;
  readonly url: string;
  readonly protocols: string | string[] | undefined;
  private readonly listeners = new Map<string, ((event: unknown) => void)[]>();

  constructor(url: string, protocols?: string | string[]) {
    this.url = url;
    this.protocols = protocols;
  }

  addEventListener(type: string, listener: (event: unknown) => void) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  send(data: string) {
    this.sent.push(data);
  }

  close(code = 1000, reason = "") {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.closedWith = { code, reason };
    if (!this.dead) this.emit("close", { code, reason });
  }

  open() {
    this.readyState = 1;
    this.emit("open", {});
  }

  receive(message: unknown) {
    this.emit("message", { data: typeof message === "string" ? message : JSON.stringify(message) });
  }

  requests(): { id: string; method: string; params: Record<string, unknown> }[] {
    return this.sent.map((frame) => JSON.parse(frame));
  }

  answer(id: string, result: unknown) {
    this.receive({ jsonrpc: "2.0", id, result });
  }

  /** Refuses the request that was sent at this place. */
  fail(index: number, code: number, message: string, data?: unknown) {
    this.receive({ jsonrpc: "2.0", id: this.requests()[index].id, error: { code, message, data } });
  }

  /** Opens the socket and answers the initialize request that the client sends first. */
  initialize(result: Record<string, unknown> = {}) {
    this.open();
    this.answer(this.requests()[0].id, {
      server_instance_id: "server",
      protocol: { major: 1, minor: 0 },
      device: { id: "device", scopes: ["read", "send"] },
      limits: { max_frame_bytes: 1_048_576 },
      capabilities: { methods: ["event.subscribe"] },
      log_epoch: "epoch-1",
      ...result,
    });
  }

  private emit(type: string, event: unknown) {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }
}

/** The sockets one client opens, oldest first. */
export function fakeSockets(): { Socket: WsConstructor; sockets: FakeSocket[] } {
  const sockets: FakeSocket[] = [];
  class Socket extends FakeSocket {
    constructor(url: string, protocols?: string | string[]) {
      super(url, protocols);
      sockets.push(this);
    }
  }
  return { Socket: Socket as unknown as WsConstructor, sockets };
}
