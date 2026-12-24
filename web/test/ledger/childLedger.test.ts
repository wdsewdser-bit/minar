import assert from "node:assert/strict";
import test from "node:test";
import { groupLedger, ledgerStatusLabel, parseLedgerEntry } from "../../src/features/ledger/ledgerGroups.ts";
import { buildChildSessionView } from "../../src/features/subagents/childView.ts";
import type { DurableEvent } from "../../src/types.ts";

const event = (seq: string, type: string, data: DurableEvent["data"]): DurableEvent => ({
  event_id: seq,
  seq,
  gseq: seq,
  stream_id: "child",
  type,
  event_version: 1,
  at_ms: 0,
  data,
});
const entry = (status: string, text = status) =>
  JSON.stringify({
    task_id: "one",
    title: "验证",
    status,
    text,
    next_step: "运行测试",
    anchors: [{ path: "web/src/App.tsx", text: "ChildSessionDialog" }],
    evidence: [23],
  });

test("Claude ledger payload survives both replay paths and folds across resumed rounds", () => {
  const content = entry("in_progress");
  const first = [
    event("1", "note.recorded", {
      note_id: "bridge-ledger-example",
      kind: "progress",
      task_key: "one",
      status: "active",
      content,
    }),
    event("2", "note.recorded", { task_key: "one", status: "blocked", content: "纯文本更新" }),
    event("3", "run.finished", { status: "succeeded" }),
  ];
  buildChildSessionView(first);
  const all = [
    ...first,
    event("4", "run.started", {}),
    ...["5", "6", "10"].map((seq, i) =>
      event(seq, "note.recorded", {
        status: "revoked",
        content: entry(i === 2 ? "superseded" : "in_progress", seq),
      }),
    ),
    event("11", "note.recorded", { content: "  ledger note\n   indented line" }),
  ];
  const incremental = buildChildSessionView(all);
  assert.deepEqual(incremental, buildChildSessionView([...all].reverse()));
  assert.deepEqual(incremental.earlier[0].notes[0], {
    seq: "1",
    content,
    taskKey: "one",
    status: "active",
    kind: "progress",
  });
  const [task, other] = groupLedger([...incremental.earlier.flatMap((round) => round.notes), ...incremental.notes]);
  assert.equal(task.title, "验证");
  assert.deepEqual(
    task.history.map((note) => note.seq),
    ["1", "2", "5", "6"],
  );
  assert.equal(task.history[1].text, "纯文本更新");
  assert.equal(task.latest.seq, "10");
  assert.equal(task.latest.status, "superseded");
  assert.equal(other.title, "其他记录");
  assert.equal(other.latest.text, "  ledger note\n   indented line");
});

test("ledger grouping prioritizes statuses, then newest decimal seq, and tolerates plain notes", () => {
  const statuses = ["revoked", "active", "todo", "unverified_evidence", "done", "in_progress", "blocked", "superseded"];
  const tasks = groupLedger(
    statuses.map((status, i) => ({ seq: String(i + 9), content: status, taskKey: status, status })),
  );
  assert.deepEqual(
    tasks.map((task) => task.id),
    ["in_progress", "active", "blocked", "unverified_evidence", "todo", "done", "superseded", "revoked"],
  );
  assert.equal(ledgerStatusLabel("unknown"), "unknown");
  assert.equal(parseLedgerEntry("{broken"), null);
  assert.equal(parseLedgerEntry('{"task_id":"x"}'), null);
  assert.equal(parseLedgerEntry(entry("done"))?.anchors[0].text, "ChildSessionDialog");
  assert.deepEqual(parseLedgerEntry(entry("done"))?.evidence, [23]);
  assert.deepEqual(
    parseLedgerEntry('{"task_id":"x","title":"X","anchors":[null,{"path":"x.ts","match":"needle","note":"提示"}]}')
      ?.anchors,
    [{ path: "x.ts", text: undefined, match: "needle", note: "提示" }],
  );
});
