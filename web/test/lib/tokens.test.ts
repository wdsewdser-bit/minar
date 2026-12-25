import assert from "node:assert/strict";
import test from "node:test";
import {
  formatTokens,
  parseContextWindowInput,
  parseOutputLimitInput,
  tokenInput,
} from "../../src/lib/format/tokens.ts";

test("token counts are short and keep one decimal while it matters", () => {
  for (const [n, text] of [
    [0, "0"],
    [800, "800"],
    [12_000, "12k"],
    [12_345, "12.3k"],
    [126_400, "126k"],
    [1_000_000, "1M"],
    [1_234_567, "1.2M"],
    [12_345_678, "12M"],
    [Number.NaN, "—"],
  ] as const)
    assert.equal(formatTokens(n), text);
});

test("a limit field shows every digit that the limit has", () => {
  assert.equal(tokenInput(128_000), "128k");
  assert.equal(tokenInput(131_072), "131072");
  assert.equal(tokenInput(null), "");
});

test("a limit field takes digits or a k suffix; an empty one clears the limit", () => {
  for (const parse of [parseContextWindowInput, parseOutputLimitInput]) {
    assert.deepEqual(parse("  "), { ok: true, value: null });
    assert.deepEqual(parse("128k"), { ok: true, value: 128_000 });
    assert.deepEqual(parse("512K"), { ok: true, value: 512_000 });
    assert.deepEqual(parse("128.5k"), { ok: true, value: 128_500 });
    assert.deepEqual(parse("131072"), { ok: true, value: 131_072 });
    for (const bad of ["abc", "1.5", "1.0001k", "-1k"]) assert.equal(parse(bad).ok, false, bad);
  }
  for (const [parse, below, above] of [
    [parseContextWindowInput, "999", "10000001"],
    [parseOutputLimitInput, "255", "2000001"],
  ] as const)
    for (const bad of [below, above])
      assert.match((parse(bad) as { error: string }).error, /^It must be between \d+ and \d+ tokens$/);
});
