import assert from "node:assert/strict";
import { test } from "node:test";
import { toolPreviews } from "../../src/features/attachments/toolPreviews.ts";

test("tool card accepts only authenticated session-owned thumbnail URLs", () => {
  const image = { url: "/api/sessions/s/attachments/att_tool_" + "a".repeat(64), width: 100, height: 200 };
  assert.deepEqual(toolPreviews([image]), [image]);
  for (const url of [
    "file:///tmp/picture.png",
    "https://foreign/image",
    "data:image/png;base64,eA==",
    "/api/sessions/s/attachments/../../secret",
  ])
    assert.deepEqual(toolPreviews([{ ...image, url }]), []);
  assert.deepEqual(toolPreviews("fake screenshot"), []);
});
