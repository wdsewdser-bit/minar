import assert from "node:assert/strict";
import { test } from "node:test";
import { revertOutcome } from "../../src/features/revert/revertFlow.ts";
import { readRevertPreview, revertReviewedParams } from "../../src/features/revert/revertPreview.ts";
import { explainError } from "../../src/lib/errors.ts";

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

test("a revert with conflicts is not reported as done", () => {
  const ctx = revertOutcome("context_only", { file_report: null, rejection: null });
  assert.deepEqual([ctx.complete, ctx.contextReverted], [true, true]);
  assert.equal(ctx.message, "Went back: Conversation only");
  const files = revertOutcome("files_only", {
    file_report: { restored_paths: ["a", "b"], conflicts: [], unrestored_paths: [], all_restored: true },
  });
  assert.deepEqual([files.complete, files.contextReverted], [true, false]);
  assert.match(files.message, /^Went back: Files only, files restored: 2/);
  const report = {
    restored_paths: ["a"],
    conflicts: [{ path_display: "src/x.ts" }],
    unrestored_paths: [],
    all_restored: false,
  };
  const conflict = revertOutcome("both", { file_report: report, rejection: { message: "refused" } });
  assert.deepEqual([conflict.complete, conflict.contextReverted], [false, true]);
  assert(!conflict.message.includes("Went back: "));
  assert.match(
    conflict.message,
    /changed elsewhere.*: 1 \(src\/x\.ts\); files restored: 1; the conversation went back/,
  );
  assert.deepEqual(revertOutcome("files_only", { file_report: report }).contextReverted, false);
  const io = revertOutcome("both", {
    file_report: {
      restored_paths: ["a"],
      conflicts: [],
      unrestored_paths: ["b", "c"],
      partial_io_error: "disk full",
      all_restored: false,
    },
  });
  assert.deepEqual([io.complete, io.contextReverted], [false, false]);
  assert.match(io.message, /disk full.*Files restored: 1, not handled: 2; the conversation did not go back/);
  assert.equal(revertOutcome("both", undefined).complete, true);
  assert.equal(revertOutcome("both", { rejection: { message: "no" } }).complete, false);
});

test("a refused restore names the missing permission, a provider refusal does not", () => {
  assert.match(explainError("session.revert: FORBIDDEN"), /exec/);
  assert.ok(!explainError("provider.save: FORBIDDEN").includes("Needs the right to restore files"));
  assert.ok(
    !explainError("FORBIDDEN").includes("The backend gave no details. Check the provider, then try again if needed"),
  );
});
