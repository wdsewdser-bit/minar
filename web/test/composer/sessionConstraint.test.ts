import { strict as assert } from "node:assert";
import { test } from "node:test";
import {
  CONSTRAINT_MAX_BYTES,
  constraintBytes,
  constraintPatch,
  readConstraintView,
  validConstraint,
} from "../../src/features/composer/sessionConstraint.ts";

const card = {
  text: "只做只读检查",
  source: { device_id: "d-1", device_label: "本地设备", seq: "42", at_ms: 10 },
  applies_to: "native_api",
};

test("task constraint form preserves exact text and validates the UTF-8 cap", () => {
  assert.equal(constraintBytes("界".repeat(400)), CONSTRAINT_MAX_BYTES);
  assert.equal(validConstraint("界".repeat(400)), true);
  assert.equal(validConstraint("界".repeat(401)), false);
  assert.equal(validConstraint(" \t\n"), false);
  assert.equal(validConstraint("a\x00b"), false);
  assert.equal(validConstraint("a\r\nb"), false);
  assert.deepEqual(constraintPatch(" 前后空格 \n"), { session_constraint: { text: " 前后空格 \n", confirmed: true } });
  assert.deepEqual(constraintPatch(null), { session_constraint: { text: null, confirmed: true } });
});

test("only a valid server revision and explicit capability enable constraint editing", () => {
  const view = (session_constraint: unknown, view_revision = "47") =>
    readConstraintView({ view_revision, summary: { session_constraint } });
  assert.equal(readConstraintView({ view_revision: "47", summary: {} }), undefined);
  assert.deepEqual(view(null), { revision: "47", constraint: null });
  assert.deepEqual(view(card), { revision: "47", constraint: card });
  assert.equal(view(card, "41"), undefined);
  assert.equal(view({ ...card, applies_to: "claude_sdk" }), undefined);
  assert.equal(view({ ...card, source: { ...card.source, device_id: null } }), undefined);
});

import { constraintRoute } from "../../src/features/composer/sessionConstraint.ts";

test("the selected route, not a provider name, controls whether constraint changes can apply", () => {
  for (const kind of ["anthropic", "responses", "chat_completions", "deepseek", "chatgpt"])
    assert.equal(constraintRoute(kind), "supported");
  for (const kind of ["gemini_native", "claude-bridge", "agy", "unfamiliar"])
    assert.equal(constraintRoute(kind), "unsupported");
  assert.equal(constraintRoute(undefined), "unknown");
});
