import assert from "node:assert/strict";
import { test } from "node:test";
import { logoutSession } from "../../src/rpc/auth.ts";

test("a failed logout keeps the dialog open", async () => {
  const originalFetch = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = (async () => {
    calls += 1;
    if (calls === 1) return new Response("unavailable", { status: 503 });
    return new Response("{}", { status: 200 });
  }) as typeof fetch;
  try {
    await assert.rejects(() => logoutSession("csrf-1", "http://127.0.0.1:1"), /503/);
    await logoutSession("csrf-1", "http://127.0.0.1:1");
    assert.equal(calls, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});
