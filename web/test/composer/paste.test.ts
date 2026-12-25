import assert from "node:assert/strict";
import { test } from "node:test";
import { pasteHandling } from "../../src/features/attachments/attachments.ts";

test("pasted text stays when files come with it", () => {
  assert.deepEqual(pasteHandling(0, "hi"), { attach: false, keepDefault: true });
  assert.deepEqual(pasteHandling(1, ""), { attach: true, keepDefault: false });
  assert.deepEqual(pasteHandling(2, "caption"), { attach: true, keepDefault: true });
});
