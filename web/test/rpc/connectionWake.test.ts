import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { fakeSockets } from "../helpers/fakeSocket.ts";

const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

async function connected(t: TestContext) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { Socket, sockets } = fakeSockets();
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: Socket,
    reconnectDelayMs: 1000,
    authProbe: async () => "unknown",
  });
  t.after(() => client.disconnect());
  const ready = client.connect();
  sockets[0].initialize();
  await ready;
  return {
    client,
    sockets,
    async pass(ms: number) {
      t.mock.timers.tick(ms);
      await settle();
    },
  };
}

test("a page that is back online reconnects at once and starts again with short pauses", async (t) => {
  const { client, sockets, pass } = await connected(t);
  sockets[0].close(1006);
  for (const pause of [1000, 2000, 4000]) {
    await pass(pause);
    sockets.at(-1)!.close(1006);
    await settle();
  }
  assert.equal(sockets.length, 4);
  await pass(1000);
  assert.equal(sockets.length, 4, "the next attempt is due in eight seconds");

  client.wake();
  assert.equal(sockets.length, 5);
  sockets[4].close(1006);
  await settle();
  await pass(1000);
  assert.equal(sockets.length, 6);
});

test("a connection that no longer answers is replaced after the page comes back", async (t) => {
  const { client, sockets, pass } = await connected(t);
  sockets[0].dead = true;
  client.wake();
  await pass(9_999);
  assert.equal(client.isConnected, true);
  await pass(1);
  assert.equal(client.isConnected, false);
  await pass(1000);
  assert.equal(sockets.length, 2);
  sockets[1].initialize();
  await settle();
  assert.equal(client.isConnected, true);
});

test("a connection that answers is kept, whatever it sends", async (t) => {
  const { client, sockets, pass } = await connected(t);
  client.wake();
  client.wake();
  assert.equal(sockets[0].requests().length, 2, "one small request asks for a sign of life");
  sockets[0].receive({ jsonrpc: "2.0", method: "server.warning", params: {} });
  await pass(10_000);
  assert.equal(client.isConnected, true);

  client.wake();
  assert.equal(sockets[0].requests().length, 3);
  sockets[0].answer(sockets[0].requests()[2].id, { items: [] });
  await pass(60_000);
  assert.deepEqual([client.isConnected, sockets.length], [true, 1]);
});

test("silence is no proof while the server still works on an earlier request", async (t) => {
  const { client, sockets, pass } = await connected(t);
  const slow = client.call("session.archive");
  client.wake();
  await pass(10_000);
  assert.equal(client.isConnected, true);
  sockets[0].answer(sockets[0].requests()[1].id, { archived: true });
  assert.deepEqual(await slow, { archived: true });
});

test("a client that was disconnected on purpose stays disconnected", async (t) => {
  const { client, sockets, pass } = await connected(t);
  client.disconnect();
  client.wake();
  await pass(60_000);
  assert.equal(sockets.length, 1);
});
