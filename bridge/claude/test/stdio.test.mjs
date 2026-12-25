// How the bridge process treats a stdout that is slow or gone.
import assert from "node:assert/strict";
import { PassThrough, Writable } from "node:stream";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { HANG_MS, startNode } from "../../test/child.mjs";
import { createBridgeServer, finishBridgeOnEof } from "../main.mjs";

const main = fileURLToPath(new URL("../main.mjs", import.meta.url));

test("a slow reader does not add listeners for every queued frame", async () => {
  const pending = [];
  const stdout = new Writable({ highWaterMark: 1, write: (_chunk, _encoding, done) => pending.push(done) });
  const server = createBridgeServer({ stdin: new PassThrough(), stdout, stderr: new PassThrough() });
  const listeners = () => stdout.listenerCount("error") + stdout.listenerCount("drain");
  const before = listeners();
  const frames = Array.from({ length: 40 }, (_, seq) => server.writeLine({ seq }));
  assert.equal(listeners(), before);
  while (pending.length > 0) {
    pending.shift()();
    await new Promise(setImmediate);
  }
  await Promise.all(frames);
  await server.flushStdout();
  server.cleanup();
});

test("a closed stdout stops the session and then ends the bridge", async () => {
  const stdout = new Writable({
    write: (_chunk, _encoding, done) => done(Object.assign(new Error("write EPIPE"), { code: "EPIPE" })),
  });
  const calls = [];
  const code = await new Promise((exit) => {
    const server = createBridgeServer({
      stdin: new PassThrough(),
      stdout,
      stderr: new PassThrough(),
      onOutputClosed: () => finishBridgeOnEof(server, { exit }),
    });
    server.session.stop = async () => calls.push("stop");
    void server.writeLine({ seq: 1 });
  });
  assert.equal(code, 0);
  assert.deepEqual(calls, ["stop"]);
});

test("the bridge process exits by itself when its host closes stdout", { timeout: HANG_MS }, async (t) => {
  const bridge = startNode(t, [main]);
  bridge.child.stdout.destroy();
  const ping = setInterval(() => bridge.send({ id: 1, op: "ping" }), 20);
  t.after(() => clearInterval(ping));
  assert.equal(await bridge.exited, 0, bridge.stderr());
  assert.equal(bridge.stderr(), "");
});
