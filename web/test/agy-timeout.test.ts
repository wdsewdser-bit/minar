import assert from "node:assert/strict";
import test from "node:test";
import { zhOnly } from "../src/prefs.ts";
import { explainError } from "../src/providerCore.ts";

test("quota exhaustion takes precedence over a transport error and preserves the reset time", () => {
  const claude = "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore) · out of usage credits";
  for (const reason of [
    "transport error: " + claude,
    "rate limited (retry_after_ms=None): " + claude,
    'rate limited (retry_after_ms=Some(1000)): HTTP 429 rate limited: {"message":"Quota exceeded; resets at 16:30 UTC"}',
  ]) {
    const summary = zhOnly(explainError(reason));
    assert.match(summary, /额度已用尽/);
    assert.doesNotMatch(summary, /连接中断/);
    assert.ok(
      summary.includes(reason.includes("Asia/Singapore") ? "resets 4:20am (Asia/Singapore)" : "resets at 16:30 UTC"),
    );
  }
  assert.match(explainError("transport error: out of usage credits"), /额度已用尽/);
  assert.match(explainError("transport error: WebSocket closed"), /连接中断/);
});
test("canonical overload and billing codes precede generic limits and network diagnostics", () => {
  for (const reason of [
    'transport error: HTTP 429 {"type":"overloaded_error"}',
    'rate limited: API Error: 429 {"type":"overloaded_error"}',
    "transport error: HTTP 529 overloaded",
  ]) {
    const summary = zhOnly(explainError(reason));
    assert.match(summary, /供应商暂时过载/);
    assert.doesNotMatch(summary, /额度|限流|连接中断/);
  }
  const billing = zhOnly(explainError('rate limited: HTTP 429 {"code":"insufficient_quota"}'));
  assert.match(billing, /余额不足.*计费上限/);
  assert.doesNotMatch(billing, /等待额度恢复|连接中断/);
});
test("AGY timeout has a specific actionable error, not a generic provider hint", () => {
  assert.match(explainError("transport error: AGY_TIMEOUT: no output"), /AGY 响应超时.*失败.*重试/);
  assert.equal(explainError("AGY 回合已提交；等待输出"), "AGY 回合已提交；等待输出");
});
