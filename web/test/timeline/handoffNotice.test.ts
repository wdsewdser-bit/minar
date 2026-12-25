import assert from "node:assert/strict";
import { test } from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { windowLabel } from "../../src/features/usage/contextUsage.ts";
import { explainError } from "../../src/lib/errors.ts";
import { backendNotices } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";

test("shows the automatic handoff grace notice until input, cancellation, or the next run", () => {
  const event = (type: string, data: Record<string, unknown> = {}) =>
    ({ type, data, run_id: "run" }) as Parameters<typeof backendNotices>[0][number];
  const message = "A new window starts. A message within 5 seconds stops it.";
  const planned = event("context.bridge_auto_handoff_planned", { message });
  assert.deepEqual(backendNotices([planned]), [message]);
  for (const type of ["input.enqueued", "context.bridge_auto_handoff_cancelled", "run.started"]) {
    assert.deepEqual(backendNotices([planned, event(type)]), [], type);
  }
});

test("a requested continuation that did not start, and a turn that was not stored, are explained after the reply", () => {
  let seq = 0;
  const event = (type: string, data: Record<string, unknown> = {}) => {
    seq += 1;
    return {
      event_id: `e${seq}`,
      stream_id: "s",
      gseq: String(seq),
      seq: String(seq),
      event_version: 1,
      at_ms: seq,
      type,
      data,
      run_id: "run",
    } as Parameters<typeof backendNotices>[0][number];
  };
  const skipped =
    "没有自动继续：这条回答的结尾在等你答复 / Not continued automatically: the reply ends by waiting for you";
  const events = [
    event("input.enqueued", { input_id: "m1", content: "go" }),
    event("message.finalized", { message_id: "m1", role: "user", content: "go" }),
    event("run.started", { run_id: "run", input_ids: ["m1"] }),
    event("run.finished", { status: "succeeded" }),
    event("provider.warning", {
      code: "TURN_PERSIST_SKIPPED",
      message: "store turn commit skipped: connection timeout",
    }),
    event("context.bridge_auto_handoff_skipped", { source: "claude_sdk", message: skipped }),
    event("context.bridge_auto_handoff_skipped", { source: "claude_sdk" }),
  ];
  const { tailNoticesByAnchor, leadingNoticesByAnchor } = getSessionTimelineProjection(events);
  const shown = [...tailNoticesByAnchor.values()].flat().map(explainError);
  assert.equal(leadingNoticesByAnchor.size, 0);
  assert.equal(shown.length, 2, shown.join("\n"));
  assert.match(shown[0], /not saved in the database\. The model forgets it when the server restarts/);
  // The page shows the half of a server text that is in its own language.
  assert.equal(shown[1], skipped.split(" / ")[1]);
});

test("a session notice that arrives while the session is open reaches the page", () => {
  const warning = (seq: number, message: string) =>
    ({
      event_id: `e${seq}`,
      stream_id: "s",
      gseq: String(seq),
      seq: String(seq),
      event_version: 1,
      at_ms: seq,
      type: "provider.warning",
      data: { code: "MODEL_FALLBACK", message },
    }) as Parameters<typeof backendNotices>[0][number];
  const log = [warning(1, "first")];
  const shown = getSessionTimelineProjection(log).orphanNotices;
  assert.equal(shown.length, 1);
  log.push(warning(2, "second"));
  // The page reads the list through a memo: the same array would count as "nothing changed".
  const next = getSessionTimelineProjection(log).orphanNotices;
  assert.notEqual(next, shown);
  assert.deepEqual([shown.length, next.length], [1, 2]);
});

test("the number of the window counts handoffs of this session only and never borrows a reason", () => {
  const ev = (seq: number, type: string, data: Record<string, unknown> = {}) =>
    ({ type, seq: String(seq), data }) as DurableEvent;
  const start = ev(1, "session.created");
  const handoff = ev(2, "context.activated", { reason: "skeletal_handoff", epoch_id: "a" });
  const same = ev(3, "context.bridge_handoff", { reason: "force", epoch_id: "a", input_tokens: 498000 });
  const revert = ev(4, "context.activated", { reason: "revert" });
  const next = ev(5, "context.activated", { reason: "skeletal_handoff", epoch_id: "b" });
  const late = ev(6, "context.bridge_handoff", { reason: "requested", epoch_id: "a" });
  const get = (events: DurableEvent[]) => windowLabel(getSessionTimelineProjection(events).window);
  assert.equal(get([start]), "This is window 1");
  assert.match(get([handoff, same]), /This is at least window 2/);
  assert.match(get([start, handoff, same, revert]), /This is window 2.*New window, the limit was reached.*498k/);
  assert.match(
    get([start, handoff, same, revert, next, late]),
    /This is window 3.*context handed over, the reason was not recorded/,
  );
  assert.match(
    get([
      start,
      handoff,
      same,
      revert,
      next,
      late,
      ev(7, "context.bridge_handoff", { reason: "requested", epoch_id: "b" }),
    ]),
    /This is window 3.*New window, the model asked for it after writing the ledger/,
  );
});
