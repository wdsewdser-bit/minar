import assert from "node:assert/strict";
import { test } from "node:test";
import { extractDiffFilesFromEvents } from "../../src/features/inspector/diffFiles.ts";
import type { DurableEvent } from "../../src/types.ts";

let seq = 0;
const event = (type: string, data: Record<string, unknown>): DurableEvent => {
  seq++;
  return {
    event_id: `e${seq}`,
    stream_id: "s1",
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms: seq,
    data,
  } as DurableEvent;
};

const hash = (digit: string) => digit.repeat(64);

/** The applied event written by describe_applied_change in crates/store/src/file_changes.rs. */
const applied = (id: string, path: string, add: number, del: number, extra: Record<string, unknown> = {}) =>
  event("file.change", {
    change_id: id,
    workspace_id: "w1",
    path_key: path.toLowerCase(),
    path,
    phase: "applied",
    before_blake3: hash("a"),
    after_blake3: hash("b"),
    call_id: null,
    lines_added: add,
    lines_removed: del,
    ...extra,
  });

/** What servers before 1.0 stored: no spelling, no counts. */
const appliedBefore10 = (id: string, path: string, extra: Record<string, unknown> = {}) => {
  const { path: _, lines_added: __, lines_removed: ___, ...data } = applied(id, path, 0, 0, extra).data;
  return event("file.change", data);
};

/** FileMutationResult in crates/tools/src/gateway.rs. */
const mutation = (id: string, path: string, diff: string, operation = "replace") => ({
  change_id: id,
  path,
  operation,
  before_rev_short: hash("a").slice(0, 8),
  before_blake3: hash("a"),
  after_rev_short: operation === "delete" ? "" : hash("b").slice(0, 8),
  after_blake3: operation === "delete" ? "" : hash("b"),
  unified_diff: diff,
});

const finished = (name: string, output: unknown) =>
  event("tool.state", {
    call_id: `call-${seq}`,
    state: "completed",
    name,
    effect_class: "write",
    output: JSON.stringify(output),
    output_truncated: false,
    display: { kind: "generic" },
  });

const diff = (path: string, body: string) => `--- ${path}\n+++ ${path}\n${body}`;
const oneForTwo = diff("src/App.tsx", "@@ -10,3 +10,4 @@\n keep\n-old\n+new\n+more\n end\n");
const summary = (events: DurableEvent[]) =>
  extractDiffFilesFromEvents(events).map((file) => [file.path, file.add, file.del, file.status]);

test("a direct edit shows its counts at once and its lines when the tool finishes", () => {
  const events = [event("file.change", { change_id: "c1", path_key: "src/app.tsx", phase: "prepared" })];
  assert.deepEqual(summary(events), []);

  events.push(applied("c1", "src/App.tsx", 2, 1));
  assert.deepEqual(summary(events), [["src/App.tsx", 2, 1, "modified"]]);
  assert.deepEqual(extractDiffFilesFromEvents(events)[0].lines, []);

  events.push(finished("edit", mutation("c1", "src/App.tsx", oneForTwo)));
  assert.deepEqual(summary(events), [["src/App.tsx", 2, 1, "modified"]]);
  const [file] = extractDiffFilesFromEvents(events);
  assert.equal(file.rev, "bbbbbbbb");
  assert.deepEqual(
    file.lines.map((line) => `${line.lineNo} ${line.kind} ${line.text}`),
    ["10 ctx keep", "11 del old", "11 add new", "12 add more", "13 ctx end"],
  );
});

test("every file tool reports its changes: write, apply_patch and run_code", () => {
  const added = (path: string) => diff(path, "@@ -0,0 +1 @@\n+hello\n");
  const events = [
    finished("write", mutation("c1", "a.txt", added("a.txt"), "create")),
    finished("apply_patch", [
      mutation("c2", "b.txt", added("b.txt"), "create"),
      mutation("c3", "old.txt", diff("old.txt", "@@ -1 +0,0 @@\n-bye\n"), "delete"),
    ]),
    finished("run_code", { ok: true, value: null, applied_changes: [mutation("c4", "c.txt", added("c.txt"))] }),
    finished("read", { path: "d.txt", content: "unified_diff" }),
    finished("run_code", { ok: true, value: { applied_changes: "not a list of changes" } }),
  ];
  assert.deepEqual(summary(events), [
    ["a.txt", 1, 0, "added"],
    ["b.txt", 1, 0, "added"],
    ["old.txt", 0, 1, "deleted"],
    ["c.txt", 1, 0, "modified"],
  ]);
});

test("a change is counted once, whether its event, its tool result or both are present", () => {
  const event1 = applied("c1", "src/App.tsx", 2, 1);
  const event2 = applied("c2", "src/App.tsx", 2, 1);
  const result = finished("run_code", {
    ok: true,
    applied_changes: [mutation("c1", "src/App.tsx", oneForTwo), mutation("c2", "src/App.tsx", oneForTwo)],
  });
  const both = [["src/App.tsx", 4, 2, "modified"]];
  assert.deepEqual(summary([event1, event2, result]), both);
  assert.deepEqual(summary([event1, event2]), both);
  assert.deepEqual(summary([result]), both);
});

test("a large change keeps its real counts when the tool result was cut or not replayed", () => {
  const cut = event("tool.state", {
    state: "completed",
    name: "write",
    output: JSON.stringify(mutation("c1", "big.txt", "x")).slice(0, 80),
    output_truncated: true,
  });
  const deferred = event("tool.state", { state: "completed", name: "write", replay_content_deferred: true });
  assert.deepEqual(summary([applied("c1", "big.txt", 5000, 0, { before_blake3: null }), cut, deferred]), [
    ["big.txt", 5000, 0, "added"],
  ]);
});

test("a failed run_code still lists the files it had written", () => {
  const failed = event("tool.state", { state: "failed", name: "run_code", error: "EXEC_ERROR: boom" });
  assert.deepEqual(summary([applied("c1", "a.ts", 3, 0), failed]), [["a.ts", 3, 0, "modified"]]);
});

test("changes stored before 1.0 get spelling and counts from the tool result", () => {
  const old = appliedBefore10("c1", "src/App.tsx");
  assert.deepEqual(summary([old]), [["src/app.tsx", 0, 0, "modified"]]);
  assert.deepEqual(summary([old, finished("edit", mutation("c1", "src/App.tsx", oneForTwo))]), [
    ["src/App.tsx", 2, 1, "modified"],
  ]);
  // The second edit of the same file must not open a second row under the lower-case name.
  assert.deepEqual(
    summary([
      old,
      finished("edit", mutation("c1", "src/App.tsx", oneForTwo)),
      appliedBefore10("c2", "src/App.tsx"),
      finished("edit", mutation("c2", "src/App.tsx", oneForTwo)),
    ]),
    [["src/App.tsx", 4, 2, "modified"]],
  );
  // A compact replay from such a server has empty payloads.
  assert.deepEqual(summary([event("file.change", {})]), []);
});

test("the status follows the whole history of a file", () => {
  const created = applied("c1", "a.ts", 1, 0, { before_blake3: null });
  const edited = applied("c2", "a.ts", 1, 1);
  const deleted = applied("c3", "a.ts", 0, 1, { after_blake3: null });
  const again = applied("c4", "a.ts", 2, 0, { before_blake3: null });
  const status = (...events: DurableEvent[]) => extractDiffFilesFromEvents(events)[0].status;
  assert.equal(status(created, edited), "added");
  assert.equal(status(created, edited, deleted), "deleted");
  assert.equal(status(deleted, again), "modified");
  assert.equal(status(deleted, again, applied("c5", "a.ts", 1, 1)), "modified");
});

test("counts cover the whole diff, the shown lines are limited", () => {
  const body = Array.from({ length: 500 }, (_, i) => `+line ${i}\n`).join("");
  const [file] = extractDiffFilesFromEvents([
    finished("write", mutation("c1", "big.txt", diff("big.txt", `@@ -0,0 +1,500 @@\n${body}`), "create")),
  ]);
  assert.equal(file.add, 500);
  assert.equal(file.lines.length, 120);
  assert.equal(file.hiddenLines, 380);
});

test("edited lines that look like file headers are counted and shown", () => {
  const sql = diff("a.sql", "@@ -1,2 +1,2 @@\n--- old comment\n+++ new\n z\n\\ No newline at end of file\n");
  const [file] = extractDiffFilesFromEvents([finished("edit", mutation("c1", "a.sql", sql))]);
  assert.deepEqual([file.add, file.del], [1, 1]);
  assert.deepEqual(
    file.lines.map((line) => line.text),
    ["-- old comment", "++ new", "z"],
  );
});

test("the list on screen is kept across unrelated events and extended by new changes", () => {
  const log = [applied("c1", "a.ts", 1, 0), event("tool.state", { name: "read", state: "completed" })];
  const first = extractDiffFilesFromEvents(log);
  log.push(event("tool.state", { name: "read", state: "completed" }));
  assert.ok(extractDiffFilesFromEvents(log) === first, "an event without file changes must not rebuild the list");
  log.push(applied("c2", "b.ts", 2, 0), applied("c3", "a.ts", 0, 1));
  assert.deepEqual(summary(log), [
    ["a.ts", 1, 1, "modified"],
    ["b.ts", 2, 0, "modified"],
  ]);
  assert.deepEqual([first[0].add, first[0].del], [1, 0], "a list already on screen does not change underneath");
  // Content loaded later replaces an event in the middle: nothing may be counted twice.
  const loaded = finished("write", mutation("c2", "b.ts", diff("b.ts", "@@ -0,0 +1,2 @@\n+x\n+y\n")));
  assert.deepEqual(summary([...log.slice(0, 2), loaded, ...log.slice(3)]), [
    ["a.ts", 1, 1, "modified"],
    ["b.ts", 2, 0, "modified"],
  ]);
});
