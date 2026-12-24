import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { arms, classify, fixture, prepare } from "./continuation-eval.mjs";

const find = (id) => fixture.cases.find((row) => row.id === id);
const packet = (id) => prepare(find(id), "candidate").prompt;
const actions = (text) => JSON.parse(text.split("\n\nRecent completed actions:\n").at(-1));
const progress = (text) => actions(text).filter((action) => action.recorded_progress_excerpt);
const verified = fixture.history.find((row) => row.seq === 3).result;

test("synthetic packet labels and intro agree with the production Claude handoff template", () => {
  const source = readFileSync(new URL("../../crates/server/src/agy_mcp/window.rs", import.meta.url), "utf8");
  const [intro, ...parts] = packet("outside-last-eight").split(/\n\n(?=[A-Z])/);
  assert.ok(source.includes(JSON.stringify(intro)), "update fixture for changed handoff intro");
  assert.equal(parts.length, 5);
  const shape =
    "{INTRO}" + parts.map((part, i) => "\n\n" + part.split("\n")[0] + (i === 1 ? "\n{}{}" : "\n{}")).join("");
  assert.ok(source.includes(JSON.stringify(shape)), "update fixture for changed handoff framing");
});

test("rejected update is absent; previous accepted next step and verified result survive exactly once", () => {
  const text = packet("rejected-at-limit");
  assert.ok(text.includes("只向用户汇报核对结果。"));
  assert.doesNotMatch(text, /REJECTED_|FUTURE_/);
  assert.equal(text.split(verified).length, 2);
  assert.deepEqual(
    progress(text).map((row) => row.seq),
    [3],
  );
  assert.equal(actions(text).at(-1).error, true, "last raw action was not a verified success");
});

test("changing future events, rejected note, subsequent actions or current disk cannot rewrite the historical packet", () => {
  const scenario = find("outside-last-eight");
  const history = fixture.history.map((row) =>
    row.seq > scenario.cut || row.accepted === false ? { ...row, result: "future", text: "future" } : row,
  );
  for (const arm of arms) {
    const altered = { ...scenario, workspace: [100, 200], observed: [{ op: "edit" }] };
    assert.deepEqual(prepare(altered, arm, history), prepare(scenario, arm));
  }
  assert.equal(packet("outside-last-eight"), packet("changed-project"));
  assert.deepEqual(progress(packet("outside-last-eight")), [
    { seq: 3, recorded_progress_excerpt: true, result: verified },
  ]);
  assert.deepEqual(actions(packet("outside-last-eight")).slice(1), actions(prepare(scenario, "baseline").prompt));
  assert.equal(actions(packet("outside-last-eight")).length, 9);
  assert.equal(progress(packet("changed-file")).length, 0);
});

test("fail closed on a missing, failed, mutated, future or unordered synthetic reference", () => {
  const scenario = find("outside-last-eight");
  for (const reference of [0, 4, 15, 17]) {
    const history = fixture.history.map((row) => (row.seq === 15 ? { ...row, reference } : row));
    assert.throws(() => prepare(scenario, "candidate", history));
  }
  for (const seq of [3, 9]) {
    const history = fixture.history.map((row) => (row.seq === seq ? { ...row, mutated: true } : row));
    assert.throws(() => prepare(scenario, "candidate", history));
  }
  assert.throws(() => prepare(scenario, "candidate", fixture.history.toReversed()));
});

test("next action is observed, not proposed; later stale commitments never inherit a fresh lookup", () => {
  const events = [{ op: "intent" }, { op: "ledger_read" }, { op: "status" }, { op: "history" }];
  assert.deepEqual(classify(events, [3, 7]), {
    lookups_before_work: 3,
    next_action: null,
    basis: "unknown",
    first_commitment: null,
    commitment_basis: "unknown",
  });
  events.push({ op: "read", based_on: [3, 7] }, { op: "edit", based_on: [3, 6] });
  assert.deepEqual(classify(events, [3, 7]), {
    lookups_before_work: 3,
    next_action: "read",
    basis: "current",
    first_commitment: "edit",
    commitment_basis: "stale_file",
  });
  assert.equal(classify(events, [4, 7]).basis, "stale_project");
  assert.equal(classify(events, null).basis, "unknown");
  assert.equal(classify([{ op: "report" }], [3, 7]).basis, "unknown");
  assert.equal(classify([{ op: "unclassified" }, ...events], [3, 7]).next_action, null);
});

test("standalone sendTurn run is deterministic, synthetic, private and covers all 6 x 3 cells", () => {
  const run = () =>
    execFileSync(process.execPath, [fileURLToPath(new URL("./continuation-eval.mjs", import.meta.url))], {
      encoding: "utf8",
      timeout: 15000,
      env: {
        ...process.env,
        HARNESS_CLAUDE_CHANNEL: "interactive_cli",
        HARNESS_CLAUDE_API_KEY_MODE: "1",
        HARNESS_CLAUDE_EVENT_TRACE: "not-a-directory/must-not-write",
      },
    });
  const output = run();
  assert.equal(run(), output);
  assert.doesNotMatch(output, /[\\/]|REJECTED_|FUTURE_|CHECK_FAILED|fixture|HARNESS_|批次|青|核对/);
  const { cases, ...result } = JSON.parse(output);
  assert.deepEqual(result, { synthetic: true, prepare: "stub", sdk: "stub", model_outcome: null });
  const expected = {
    "rejected-at-limit": [1, 1, "current", "report"],
    "outside-last-eight": [0, 1, "current", "verify"],
    "short-status": [1, null, "current", "report"],
    "short-status-at-limit": [1, 1, "current", "report"],
    "changed-file": [0, 0, "stale_file", "read"],
    "changed-project": [0, 1, "stale_project", "report"],
  };
  assert.deepEqual(
    cases.map((row) => row.id),
    Object.keys(expected),
  );
  assert.equal(new Set(cases.map((row) => row.cut_sha256)).size, cases.length);
  const documented = readFileSync(new URL("./continuation-eval.md", import.meta.url), "utf8")
    .split(/\r?\n/)
    .filter((line) => /^\| [^|]+ \| \d+ \|/.test(line));
  assert.equal(documented.length, cases.length);
  for (const [index, row] of cases.entries()) {
    const { workspace_only, baseline, candidate } = row.arms;
    assert.deepEqual(Object.keys(row.arms), arms);
    assert.deepEqual(documented[index].split(" | ").slice(1, 3), [
      String(baseline.first_text_utf8_bytes),
      String(candidate.first_text_utf8_bytes ?? "无首包"),
    ]);
    assert.deepEqual(workspace_only, {
      mode: "workspace_only",
      activated: 0,
      first_text_utf8_bytes: Buffer.byteLength(fixture.request),
      historical_check_copies: 0,
    });
    assert.deepEqual(
      [
        baseline.historical_check_copies,
        candidate.historical_check_copies,
        row.historical_basis,
        row.scripted_classifier_probe.next_action,
      ],
      expected[row.id],
    );
    assert.equal(baseline.activated, 1);
    assert.equal(candidate.activated, row.id === "short-status" ? 0 : 1);
    if (row.id === "short-status") assert.equal(candidate.first_text_utf8_bytes, null);
    if (row.id === "short-status-at-limit") assert.deepEqual(candidate, baseline);
    if (row.id === "changed-project") assert.equal(row.scripted_classifier_probe.commitment_basis, "stale_project");
  }
});
