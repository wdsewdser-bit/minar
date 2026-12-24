import assert from "node:assert/strict";
import test from "node:test";
import { outputSourceLabel } from "../../src/features/settings/outputLimit.ts";

test("output limits name their source", () => {
  assert.equal(outputSourceLabel("override"), "单独设置");
  assert.equal(outputSourceLabel("known"), "已知能力");
  assert.equal(outputSourceLabel("default"), "全局默认");
});
