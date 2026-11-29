import { test } from "node:test";
import assert from "node:assert/strict";
import { formatMessageTime } from "../src/messageTime.ts";

test("message time shows the date only when it is not today", () => {
  const now = new Date(2026, 10, 29, 20, 0).getTime();
  assert.equal(formatMessageTime(new Date(2026, 10, 29, 0, 5).getTime(), now), "00:05");
  assert.equal(formatMessageTime(new Date(2026, 10, 28, 23, 59).getTime(), now), "11月28日 23:59");
  assert.equal(formatMessageTime(new Date(2025, 0, 2, 9, 7).getTime(), now), "2025年1月2日 09:07");
});
