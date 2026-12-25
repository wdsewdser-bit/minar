import { HarnessRpcClient } from "../../src/rpc/client.ts";
import type { InitializeResult } from "../../src/types.ts";
import { type FakeSocket, fakeSockets } from "./fakeSocket.ts";

export async function connectedClient(
  initOverrides: Partial<InitializeResult> = {},
  onNotification?: ConstructorParameters<typeof HarnessRpcClient>[0]["onNotification"],
) {
  const { Socket, sockets } = fakeSockets();
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: Socket,
    reconnectDelayMs: 50000,
    onNotification,
  });
  const connected = client.connect();
  const ws = sockets[0];
  ws.initialize({
    capabilities: { methods: ["event.subscribe", "session.events"], ephemeral_blocks_v1: true },
    ...initOverrides,
  });
  await connected;
  return { client, ws, sockets };
}

export const nextTurn = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

export const answer = (ws: FakeSocket, index: number, result: unknown) =>
  ws.receive({ jsonrpc: "2.0", id: JSON.parse(ws.sent[index]).id, result });

export const requestMethod = (ws: FakeSocket, index: number) => JSON.parse(ws.sent[index]).method;

export function syncBaseline(ws: FakeSocket, key: string) {
  ws.receive({
    jsonrpc: "2.0",
    method: "subscription.snapshot",
    params: {
      subscription_key: key,
      cut_gseq: "12",
      chunk_index: "0",
      complete: true,
      timeline: [],
      live_blocks: [],
    },
  });
  ws.receive({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: {
      subscription_key: key,
      gseq: "12",
      log_epoch: "epoch-1",
    },
  });
}
