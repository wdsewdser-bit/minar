import test from "node:test";
import assert from "node:assert/strict";
import { decisionNotice, decisionPatch, type DecisionSettings } from "../src/decisionCore.ts";
const base: DecisionSettings = { api_key_env: "GEMINI_API_KEY", prefetch_backend: "low", prefetch_locate: "local", prefetch_threshold: 0.5, relevance_threshold: 0.5, max_files: 4, timeout_ms: 2000, configured: false, reason: "未配置 key" };
test("default low backend never warns about an optional missing key", () => assert.equal(decisionNotice(base), null));
test("selected decision backend reports missing, invalid and successful key states", () => {
  assert.match(decisionNotice({ ...base, prefetch_backend: "gemini" })!, /未配置/);
  assert.match(decisionNotice({ ...base, prefetch_backend: "gemini", configured: true, reason: "key 无效（401）" })!, /401/);
  assert.equal(decisionNotice({ ...base, prefetch_backend: "gemini", configured: true, reason: null }), null);
  assert.match(decisionNotice({ ...base, prefetch_backend: "gemini", reason: "调用超时" })!, /超时/);
});
test("settings updates persist only allowed fields, never echo keys or status", () => {
  const p = decisionPatch(base);assert.equal(p.api_key_env, "GEMINI_API_KEY");assert.equal(p.prefetch_locate, "local");assert.equal("api_key" in p, false);assert.equal("configured" in p, false);assert.equal("reason" in p, false);
});
