import assert from "node:assert/strict";
import { test } from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { fakeSockets } from "../helpers/fakeSocket.ts";

test("a request always carries an object of parameters, and a command carries its id", async (t) => {
  const { Socket, sockets } = fakeSockets();
  const client = new HarnessRpcClient({ url: "ws://test.invalid/rpc", WebSocketImpl: Socket });
  t.after(() => client.disconnect());
  const ready = client.connect();
  sockets[0].initialize();
  await ready;
  const sent = () => sockets[0].requests().at(-1)!;

  const devices = client.call("device.list");
  assert.deepEqual([sent().method, sent().params], ["device.list", {}]);
  sockets[0].answer(sent().id, { items: [] });
  assert.deepEqual(await devices, { items: [] });

  const revoked = client.mutate("device.revoke", { device_id: "d1" }, { commandId: "c1" });
  const { command, ...params } = sent().params as { command: { id: string; created_at_ms: number } };
  assert.deepEqual(params, { device_id: "d1" });
  assert.equal(command.id, "c1");
  assert.ok(command.created_at_ms > 0);
  sockets[0].answer(sent().id, {});
  await revoked;
});
