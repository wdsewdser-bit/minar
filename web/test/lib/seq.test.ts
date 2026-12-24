import assert from "node:assert/strict";
import { test } from "node:test";
import { isChoiceOverrideActive } from "../../src/features/sessions/choiceOverride.ts";
import { compareSeq, laterSeq } from "../../src/lib/seq.ts";
import type { TierBindingTarget } from "../../src/types.ts";

// A model chosen here only counts until the view has caught up with that change (lastSeq).
test("sequence numbers are compared as numbers of any length", () => {
  const target: TierBindingTarget = {
    provider_id: "openai",
    model_id: "gpt-5",
    default_thinking: "high",
  };
  const override = { target, seq: "9007199254740995" }; // > Number.MAX_SAFE_INTEGER

  assert.equal(compareSeq("9007199254740994", "9007199254740995"), -1);
  assert.equal(compareSeq("9007199254740995", "9007199254740995"), 0);
  assert.equal(compareSeq("9007199254740996", "9007199254740995"), 1);
  assert.equal(compareSeq("10", "9"), 1);
  assert.equal(compareSeq("007", "7"), 0);
  assert.equal(compareSeq(undefined, "0"), 0);
  assert.equal(compareSeq("no number", "1"), -1);
  assert.equal(laterSeq("9", "10"), "10");

  assert.equal(isChoiceOverrideActive(undefined, "10"), false);
  assert.equal(isChoiceOverrideActive(override, undefined), true);
  assert.equal(isChoiceOverrideActive(override, "9007199254740994"), true);
  assert.equal(isChoiceOverrideActive(override, "9007199254740995"), false);
  assert.equal(isChoiceOverrideActive(override, "9007199254740996"), false);
});
