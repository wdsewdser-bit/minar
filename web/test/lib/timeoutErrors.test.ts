import assert from "node:assert/strict";
import test from "node:test";
import { explainError } from "../../src/lib/errors.ts";

test("quota exhaustion takes precedence over a transport error and preserves the reset time", () => {
  const claude = "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore) · out of usage credits";
  for (const reason of [
    "transport error: " + claude,
    "rate limited (retry_after_ms=None): " + claude,
    'rate limited (retry_after_ms=Some(1000)): HTTP 429 rate limited: {"message":"Quota exceeded; resets at 16:30 UTC"}',
  ]) {
    const summary = explainError(reason);
    assert.match(
      summary,
      /The quota of the provider is used up, or it limits the requests\. Try again when the quota is back/,
    );
    assert.doesNotMatch(
      summary,
      /The connection was lost or took too long\. Check the network and the provider, then try again/,
    );
    assert.ok(
      summary.includes(reason.includes("Asia/Singapore") ? "resets 4:20am (Asia/Singapore)" : "resets at 16:30 UTC"),
    );
  }
  assert.match(
    explainError("transport error: out of usage credits"),
    /The quota of the provider is used up, or it limits the requests\. Try again when the quota is back/,
  );
  assert.match(
    explainError("transport error: WebSocket closed"),
    /The connection was lost or took too long\. Check the network and the provider, then try again/,
  );
});
test("canonical overload and billing codes precede generic limits and network diagnostics", () => {
  for (const reason of [
    'transport error: HTTP 429 {"type":"overloaded_error"}',
    'rate limited: API Error: 429 {"type":"overloaded_error"}',
    "transport error: HTTP 529 overloaded",
  ]) {
    const summary = explainError(reason);
    assert.match(summary, /The provider is overloaded\. Try again in a moment/);
    assert.doesNotMatch(
      summary,
      /Quota|The quota of the provider is used up, or it limits the requests\. Try again when the quota is back|The connection was lost or took too long\. Check the network and the provider, then try again/,
    );
  }
  const billing = explainError('rate limited: HTTP 429 {"code":"insufficient_quota"}');
  assert.match(
    billing,
    /The balance at the provider is used up, or its billing limit is reached\. Check the account there, then try again/,
  );
  assert.doesNotMatch(
    billing,
    /The quota of the provider is used up, or it limits the requests\. Try again when the quota is back|The connection was lost or took too long\. Check the network and the provider, then try again/,
  );
});
test("AGY timeout has a specific actionable error, not a generic provider hint", () => {
  assert.match(
    explainError("transport error: AGY_TIMEOUT: no output"),
    /AGY did not answer in time and the turn failed\. You can try again/,
  );
});
test("a sentence of the server that says itself what happened is not replaced by a general hint", () => {
  for (const sentence of [
    "The connection check failed (HTTP 500); check the address, the key or the provider",
    "The main provider connect is not available; b answers this turn with c",
    "The warm-up could not connect",
    "(The last turn was cancelled and is not finished.)",
    "An earlier revert was interrupted. These files could not be restored and stay as they are: a.ts",
    "Interrupted by a restart of the server; it can be tried again",
    "The key is not valid or has expired (HTTP 401)",
  ])
    assert.equal(explainError(sentence), sentence);
});
