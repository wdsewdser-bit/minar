import assert from "node:assert/strict";
import test from "node:test";
import { example, replay } from "./mistake-shadow.mjs";

const [failure, fix, probe, , , batch, isolated, retry] = example();
const labels = (rows) => replay(rows).map((r) => r.after);

test("CLI fixture: no future leakage, and no claim that the optional item succeeded", () => {
  const rows = example();
  const result = replay(rows);
  assert.deepEqual(result, [
    {
      seq: 3,
      before: "silent",
      after: "candidate",
      authority: "none",
      failure: { seq: 1, window: 1, reason: "invalid-regex" },
      replacement: { seq: 2, window: 1, form: "js-escaped", status: "ok" },
    },
    { seq: 5, before: "silent", after: "silent", authority: "none" },
    {
      seq: 8,
      before: "silent",
      after: "candidate",
      authority: "none",
      failure: { seq: 6, window: 2, reason: "glob-error" },
      replacement: { seq: 7, window: 2, form: "isolated-glob", status: "partial" },
    },
    { seq: 9, before: "silent", after: "silent", authority: "none" },
  ]);
  for (const row of rows) {
    assert.deepEqual(
      replay(rows.slice(0, row.seq)),
      result.filter((r) => r.seq <= row.seq),
    );
  }
});

test("synthetic JS escape: an invalid group becomes a checked literal match", () => {
  const inputs = ["a(b", "ab", "abc"];
  const matches = (pattern) => {
    const re = new RegExp(pattern);
    return inputs.flatMap((value, i) => (re.test(value) ? [i + 1] : []));
  };
  assert.throws(() => matches("a(b"), SyntaxError);
  const completed = matches("a\\(b");
  assert.deepEqual(completed, [1]);
  assert.deepEqual(labels([failure, { ...fix, completed }, probe]), ["candidate"]);
});

test("wrong, stale, absent or unverified alternatives cannot complete a pair", () => {
  assert.deepEqual(labels([failure, probe]), ["silent"]);
  assert.deepEqual(labels([fix, probe]), ["silent"]);
  for (const patch of [
    { repairOf: undefined },
    { repairOf: 2 },
    { action: failure.action },
    { target: 9 },
    { status: "failed" },
    { reason: "permission" },
    { form: "js-string" },
    { completed: [] },
    { completed: undefined },
    { completed: [2] },
    { completed: [1, 1] },
    { required: [2] },
    { form: "isolated-glob" },
    { source: "assistant" },
    { source: "user" },
  ]) {
    assert.deepEqual(labels([failure, { ...fix, ...patch }, probe]), ["silent"]);
  }
  assert.deepEqual(labels([failure, { ...failure, seq: 2 }, { ...fix, seq: 3 }, { ...probe, seq: 4 }]), ["silent"]);
});

test("glob requires the same optional failure and exactly the predeclared required successes", () => {
  const check = (patch) => labels([batch, { ...isolated, ...patch }, retry]);
  assert.deepEqual(check({ completed: [3, 2] }), ["candidate"]);
  for (const patch of [
    { status: "ok" },
    { reason: "timeout" },
    { failedItem: 2 },
    { failedItem: undefined },
    { optional: 5, failedItem: 5 },
    { optional: 2, failedItem: 2 },
    { completed: [2] },
    { completed: [2, 3, 4] },
    { completed: [2, 2, 3] },
    { completed: undefined },
  ])
    assert.deepEqual(check(patch), ["silent"]);
  assert.deepEqual(labels([{ ...batch, failedItem: 3 }, isolated, retry]), ["silent"]);
});

test("timeouts, permissions, expected failures and missing context never teach", () => {
  for (const patch of [
    { status: "timeout" },
    { status: "permission" },
    { status: "cancelled" },
    { intent: "expected-failure" },
    { intent: undefined },
    { source: undefined },
    { owner: "conflict" },
    { owner: undefined },
    { version: undefined },
    { actor: undefined },
    { stage: undefined },
    { window: 0 },
    { task: undefined },
    { session: undefined },
    { required: [] },
    { required: [1, 1] },
    { required: Array.from({ length: 65 }, (_, i) => i + 1) },
  ]) {
    assert.deepEqual(labels([{ ...failure, ...patch }, fix, probe]), ["silent"]);
    assert.deepEqual(labels([failure, { ...fix, ...patch }, probe]), ["silent"]);
  }
});

test("only the exact original candidate action is eligible, before seeing a result", () => {
  for (const patch of [
    { target: 2 },
    { action: 2 },
    { form: "js-escaped" },
    { required: [2] },
    { intent: "expected-failure" },
    { owner: "unknown" },
    { owner: "conflict" },
    { source: "user" },
    { status: "failed" },
    { completed: [1] },
  ])
    assert.deepEqual(labels([failure, fix, { ...probe, ...patch }]), ["silent"]);
  assert.deepEqual(labels([batch, isolated, { ...retry, optional: 9 }]), ["silent"]);
});

test("neither a child nor a separate session can complete, retrieve or purge the parent pair", () => {
  for (const other of [{ actor: 2 }, { session: 2 }]) {
    assert.deepEqual(labels([failure, { ...fix, ...other }, probe]), ["silent"]);
    assert.deepEqual(labels([failure, fix, { ...probe, ...other }, { ...probe, seq: 4 }]), ["silent", "candidate"]);
    assert.deepEqual(labels([{ ...failure, ...other }, { ...fix, ...other }, probe]), ["silent"]);
  }
  assert.deepEqual(labels([probe]), ["silent"]); // no state across replays
});

test("expiry is irreversible across scope changes, resets, owner updates and rewinds", () => {
  for (const patch of [
    { task: 2 },
    { stage: 2 },
    { version: 2 },
    { kind: "reset" },
    { source: "user" },
    { owner: "conflict" },
    { version: undefined },
  ]) {
    const rows = [failure, fix, { ...probe, ...patch }, { ...probe, seq: 4 }];
    assert.ok(replay(rows).every((r) => r.after === "silent"));
    assert.deepEqual(labels([failure, { ...fix, ...patch }, probe]), ["silent"]);
  }
  assert.deepEqual(labels([batch, isolated, { ...retry, window: 1 }, { ...retry, seq: 9 }]), ["silent", "silent"]);
});

test("later re-verification updates only subsequent labels, without mutating earlier evidence", () => {
  const result = replay([failure, fix, probe, { ...fix, seq: 4 }, { ...probe, seq: 5 }]);
  assert.deepEqual(
    result.map((r) => r.replacement.seq),
    [2, 4],
  );
});

test("later original success or replacement failure withdraws prior evidence", () => {
  for (const newer of [
    { ...failure, status: "ok", reason: undefined },
    { ...fix, status: "failed" },
  ]) {
    assert.deepEqual(labels([failure, fix, probe, { ...newer, seq: 4 }, { ...probe, seq: 5 }]), [
      "candidate",
      "silent",
    ]);
  }
});

test("bounded observation set evicts old evidence instead of reviving it", () => {
  for (const [field, count] of [
    ["target", 16],
    ["actor", 32],
  ]) {
    const fill = Array.from({ length: count }, (_, i) => ({ ...failure, seq: 3 + i, [field]: i + 2 }));
    assert.deepEqual(labels([failure, fix, ...fill, { ...probe, seq: 3 + count }]), ["silent"]);
  }
});

test("input order must be auditable and report never copies text or diagnostics", () => {
  for (const rows of [[failure, failure], [fix, failure], [{ ...failure, seq: undefined }]]) {
    assert.throws(() => replay(rows), /increasing event ordinals/);
  }
  const rows = example().map((row) => Object.freeze({ ...row, body: "untrusted text" }));
  assert.deepEqual(replay(rows), replay(example()));
});
