import assert from "node:assert/strict";
import test from "node:test";
import {
  type CompanionSnapshot,
  exposesNativePersistent,
  lostCompanionRun,
} from "../../src/features/companion/companion.ts";

const verified: CompanionSnapshot = {
  instance_id: "brain-a",
  configured: true,
  check: "ready",
  capability: { model: "gpt-6.3-astra", effort: "persistent", transport: "codex-app-server", auth: "chatgpt" },
  run: null,
};

test("the in-Minar ∞ entry requires the verified exact native 6.3 Astra capability", () => {
  assert.equal(exposesNativePersistent(verified), true);
  for (const patch of [
    { model: "gpt-6.2-astra" },
    { effort: "max" },
    { effort: "goal" },
    { transport: "responses" },
    { auth: "api-key" },
  ])
    assert.equal(exposesNativePersistent({ ...verified, capability: { ...verified.capability!, ...patch } }), false);
  assert.equal(exposesNativePersistent({ ...verified, check: "unchecked" }), false);
  assert.equal(exposesNativePersistent({ ...verified, check: "unavailable", capability: null }), false);
  assert.equal(exposesNativePersistent({ ...verified, configured: false }), false);
  assert.equal(exposesNativePersistent(undefined), false);
});

test("an active run lost across a brain restart is uncertain, not stopped", () => {
  const active: CompanionSnapshot = {
    ...verified,
    run: { id: "turn", status: "running", thread_id: "thread", turn_id: "turn", text: "", truncated: false },
  };
  assert.equal(lostCompanionRun(active, { ...verified, instance_id: "brain-b" }), true);
  assert.equal(lostCompanionRun(active, { ...active, run: { ...active.run!, status: "interrupted" } }), false);
  assert.equal(lostCompanionRun(verified, { ...verified, instance_id: "brain-b" }), false);
});
