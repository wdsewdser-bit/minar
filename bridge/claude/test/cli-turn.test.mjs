// The turn of the Claude CLI in print mode, with a child process that exists only in memory.

import assert from "node:assert/strict";
import { EventEmitter, once } from "node:events";
import { PassThrough } from "node:stream";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";

const RESULT = { type: "result", subtype: "success", is_error: false, session_id: "s1", result: "done" };

/** Starts a turn whose CLI does what `script(child)` says. */
async function turn(script) {
  const events = [];
  const session = new ClaudeBridgeSession({
    emitEvent: (event) => events.push(event),
    selfCheckFn: async () => ({
      sdk: { available: false },
      cli: { available: true, resume_session_at_supported: true },
      preferred_transport: "cli",
      warnings: [],
    }),
    cliSpawn: () => {
      const child = new EventEmitter();
      child.stdin = new PassThrough();
      child.stdout = new PassThrough();
      child.stderr = new PassThrough();
      child.kill = () => child.emit("close", null, "SIGTERM");
      setImmediate(() => script(child));
      return child;
    },
  });
  await session.initialize();
  const { completion } = await session.sendTurn({ prompt: "hello" });
  completion.catch(() => {});
  return { session, events, completion };
}

/** Writes and waits until the reader has it. */
async function write(stream, text) {
  stream.write(text);
  await new Promise(setImmediate);
}

test("a failed CLI reports the end of its stderr", async () => {
  const { session, completion } = await turn(async (child) => {
    for (let i = 0; i < 200; i++) await write(child.stderr, `${i} ${"x".repeat(1000)}\n`);
    await write(child.stderr, "the reason");
    child.emit("close", 3, null);
  });
  const error = await completion.then(assert.fail, (e) => e);
  assert.equal(error.code, "CLI_EXITED_NONZERO");
  assert.match(error.message, /^Claude CLI exited with code=3 signal=null: x+\nthe reason$/);
  assert.equal(error.details.stderr.length, 400);
  assert.ok(error.details.stderr.endsWith("\nthe reason"));
  await session.stop();
});

test("a line of the CLI may come in pieces, the last one without a line end", async () => {
  const text = JSON.stringify(RESULT);
  const { session, events, completion } = await turn(async (child) => {
    await write(child.stdout, "not json\n\n");
    await write(child.stdout, text.slice(0, 20));
    await write(child.stdout, text.slice(20));
    child.emit("close", 0, null);
  });
  assert.equal((await completion).result_text, "done");
  const warnings = events.filter((e) => e.event === "warning").map((e) => e.data.code);
  assert.deepEqual(warnings, ["CLI_NON_JSON_STDOUT"]);
  await session.stop();
});

test("the result ends the input of the CLI", async () => {
  const { session, completion } = await turn(async (child) => {
    child.stdin.resume();
    const ended = once(child.stdin, "end");
    await write(child.stdout, JSON.stringify(RESULT) + "\n");
    await ended;
    child.emit("close", 0, null);
  });
  assert.equal((await completion).session_id, "s1");
  await session.stop();
});

test("a CLI that ends without a result is an error", async () => {
  const { session, completion } = await turn((child) => child.emit("close", 0, null));
  await assert.rejects(completion, { code: "CLI_EOF_WITHOUT_RESULT" });
  await session.stop();
});
