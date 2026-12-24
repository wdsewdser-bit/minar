import assert from "node:assert/strict";
import { test } from "node:test";
import { AsyncInputQueue } from "../pending.mjs";
import { validPrompt } from "../user-content.mjs";

test("image-only SDK queue preserves content rather than stringifying", async () => {
  const content = [{ type: "image", source: { type: "base64", media_type: "image/png", data: "eA==" } }];
  assert.equal(validPrompt(content), true);
  const queue = new AsyncInputQueue(content, "sid");
  assert.deepEqual((await queue[Symbol.asyncIterator]().next()).value.message.content, content);
  queue.end();
});
test("reject invalid multimodal prompts", () => {
  for (const v of [
    [],
    null,
    [{ type: "tool_result" }],
    [{ type: "image", source: { type: "url", url: "file:///secret" } }],
  ])
    assert.equal(validPrompt(v), false);
});
