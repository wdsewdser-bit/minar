import test from "node:test";
import assert from "node:assert/strict";
import { formatOutputLimit, outputSourceLabel, parseOutputLimitInput } from "../src/outputLimitCore.ts";

test("output limit input parses k suffix, blank clears, rejects out of range", () => {
  assert.deepEqual(parseOutputLimitInput("128k"), { ok: true, value: 128000 });
  assert.deepEqual(parseOutputLimitInput("131072"), { ok: true, value: 131072 });
  assert.deepEqual(parseOutputLimitInput("  "), { ok: true, value: null });
  assert.equal(parseOutputLimitInput("10").ok, false);
  assert.equal(parseOutputLimitInput("3000k").ok, false);
  assert.equal(parseOutputLimitInput("abc").ok, false);
});

test("output limit display and source labels", () => {
  assert.equal(formatOutputLimit(128000), "128k");
  assert.equal(formatOutputLimit(131072), "131072");
  assert.equal(formatOutputLimit(null), "");
  assert.equal(outputSourceLabel("override"), "单独设置");
  assert.equal(outputSourceLabel("known"), "已知能力");
  assert.equal(outputSourceLabel("default"), "全局默认");
});
