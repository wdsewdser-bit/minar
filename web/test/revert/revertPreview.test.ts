import assert from "node:assert/strict";
import test from "node:test";
import { readRevertPreview, revertReviewedParams } from "../../src/features/revert/revertPreview.ts";

const raw = {
  expected_seq: "9007199254740995",
  target_through_seq: "9007199254740993",
  mode: "both",
  context_messages_removed: 2,
  context_messages_restored: 0,
  paths: [{ path: "examples/a.txt", action: "restore" }],
  conflicts: [],
  path_count: 1,
  conflict_count: 0,
  fingerprint: "f".repeat(64),
};

test("a reviewed flashback commits the exact displayed mode, message, revision, and fingerprint", () => {
  const plan = readRevertPreview(raw, "both");
  assert.ok(plan);
  const reviewed = { sessionId: "s", messageId: "m", plan };
  assert.deepEqual(revertReviewedParams(reviewed, "s", "m", "both", "9007199254740994", true), {
    session_id: "s",
    before_message_id: "m",
    mode: "both",
    expected_seq: raw.expected_seq,
    reviewed_fingerprint: raw.fingerprint,
  });
  assert.equal(revertReviewedParams(reviewed, "s", "m", "both", "9007199254740996", true), undefined);
  assert.equal(revertReviewedParams(reviewed, "s", "other", "both", raw.expected_seq, true), undefined);
  assert.equal(revertReviewedParams(reviewed, "other", "m", "both", raw.expected_seq, true), undefined);
  assert.equal(revertReviewedParams(reviewed, "s", "m", "files_only", raw.expected_seq, true), undefined);
  assert.equal(revertReviewedParams(undefined, "s", "m", "both", raw.expected_seq, true), undefined);
});

test("incomplete or conflicted flashback plans cannot be confirmed; older backends retain their existing confirmation", () => {
  for (const source of [
    { ...raw, path_count: 2 },
    {
      ...raw,
      conflict_count: 1,
      conflicts: [{ path: "settings.ts", code: "RESTORE_EXTERNAL_MODIFIED", reason: "external edit" }],
    },
  ]) {
    const plan = readRevertPreview(source, "both");
    assert.ok(plan);
    assert.equal(
      revertReviewedParams({ sessionId: "s", messageId: "m", plan }, "s", "m", "both", raw.expected_seq, true),
      undefined,
    );
  }
  assert.equal(readRevertPreview({ ...raw, fingerprint: "bogus" }, "both"), undefined);
  assert.equal(readRevertPreview({ ...raw, paths: [{ path: "a", action: "wreck" }] }, "both"), undefined);
  assert.deepEqual(revertReviewedParams(undefined, "s", "m", "context_only", "9", false), {
    session_id: "s",
    before_message_id: "m",
    mode: "context_only",
    expected_seq: "9",
  });
});
