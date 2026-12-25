import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { readMessages } from "../../test/child.mjs";
import { createBridgeServer } from "../main.mjs";
import { OPERATIONS } from "../operations.mjs";

test("the server knows exactly the operations of the bridge", () => {
  const { operations } = JSON.parse(readFileSync(new URL("../protocol.json", import.meta.url), "utf8"));
  assert.deepEqual(operations, Object.keys(OPERATIONS));
});

test("a request that names no operation of the bridge gets an answer that says so", async (t) => {
  const [stdin, stdout] = [new PassThrough(), new PassThrough()];
  const answers = readMessages(stdout);
  const server = createBridgeServer({ stdin, stdout, stderr: new PassThrough() });
  t.after(server.cleanup);
  for (const [id, op, code] of [
    ["unknown", "sing", "UNKNOWN_OP"],
    ["inherited", "constructor", "UNKNOWN_OP"],
    ["number", 1, "INVALID_REQUEST"],
    ["missing", undefined, "INVALID_REQUEST"],
  ]) {
    stdin.write(JSON.stringify({ id, op }) + "\n");
    const answer = await answers.waitFor((message) => message.id === id);
    assert.equal(answer.ok, false);
    assert.equal(answer.error.code, code, id);
  }
  stdin.write("null\n");
  assert.equal((await answers.waitFor((message) => message.id === null)).error.code, "INVALID_REQUEST");
});
