import assert from "node:assert/strict";
import test from "node:test";
import { outputSourceLabel } from "../../src/features/settings/outputLimit.ts";

test("output limits name their source", () => {
  assert.equal(outputSourceLabel("override"), "own setting");
  assert.equal(outputSourceLabel("known"), "known limit");
  assert.equal(outputSourceLabel("default"), "global default");
});
