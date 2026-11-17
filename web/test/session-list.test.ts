import assert from "node:assert/strict";
import test from "node:test";
import {
  createInitialState,
  directorySessionIds,
  partitionSessions,
  reduceState,
  sortSessions,
} from "../src/stateCore.ts";
import { explainError } from "../src/providerCore.ts";
import type { DurableEvent } from "../src/types.ts";

function makeEvt(
  gseq: number,
  streamId: string,
  type: string,
  atMs: number,
  data: Record<string, unknown> = {},
): DurableEvent {
  return {
    event_id: `evt-${gseq}`,
    stream_id: streamId,
    seq: String(gseq),
    gseq: String(gseq),
    type,
    event_version: 1,
    at_ms: atMs,
    data,
  };
}

test("new sessions sort to the top and reorder in real time on user message and turn completion", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [
      {
        session_id: "s1",
        title: "Old Session",
        baseline_tier: "med",
        active_tier: "med",
        archived: false,
        seq: "1",
        last_active_at_ms: 1000,
        last_event_gseq: "1",
      },
      {
        session_id: "s2",
        title: "Newer Session",
        baseline_tier: "med",
        active_tier: "med",
        archived: false,
        seq: "1",
        last_active_at_ms: 2000,
        last_event_gseq: "2",
      },
    ],
  });

  // Newer s2 is on top initially.
  assert.deepEqual(
    partitionSessions(state.sessions).active.map((s) => s.session_id),
    ["s2", "s1"],
  );

  // Creating s3 puts it at the top immediately.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(3, "s3", "session.created", 3000, {
      session_id: "s3",
      title: "Brand New",
      baseline_tier: "med",
      active_tier: "med",
    }),
  });
  assert.deepEqual(
    partitionSessions(state.sessions).active.map((s) => s.session_id),
    ["s3", "s2", "s1"],
  );

  // Sending a user message on s1 moves s1 to the top immediately.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(4, "s1", "input.enqueued", 4000, {
      message_id: "m1",
      text: "ping",
    }),
  });
  assert.deepEqual(
    partitionSessions(state.sessions).active.map((s) => s.session_id),
    ["s1", "s3", "s2"],
  );

  // Completing a turn on s2 moves s2 to the top immediately.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(5, "s2", "run.finished", 5000, {
      run_id: "run-2",
      status: "succeeded",
    }),
  });
  assert.deepEqual(
    partitionSessions(state.sessions).active.map((s) => s.session_id),
    ["s2", "s1", "s3"],
  );
});

test("same-millisecond activity breaks ties deterministically by lastEventGseq descending", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(10, "s1", "session.created", 9000, { title: "First" }),
  });
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(11, "s2", "session.created", 9000, { title: "Second" }),
  });
  assert.deepEqual(
    sortSessions(Object.values(state.sessions)).map((s) => s.session_id),
    ["s2", "s1"],
  );
});

test("archive, unarchive, and delete partition and clean up sessions cleanly", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [
      {
        session_id: "s1",
        title: "Keep",
        archived: false,
        seq: "1",
        last_active_at_ms: 1000,
        last_event_gseq: "1",
      },
      {
        session_id: "s2",
        title: "Archive Target",
        archived: false,
        seq: "1",
        last_active_at_ms: 2000,
        last_event_gseq: "2",
      },
    ],
  });

  // Archive s2 via session.changed event.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(3, "s2", "session.changed", 3000, {
      session_id: "s2",
      patch: { archived: true },
    }),
  });
  let parts = partitionSessions(state.sessions);
  assert.deepEqual(parts.active.map((s) => s.session_id), ["s1"]);
  assert.deepEqual(parts.archived.map((s) => s.session_id), ["s2"]);

  // Unarchive s2 restores it to active list on top.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(4, "s2", "session.changed", 4000, {
      session_id: "s2",
      patch: { archived: false },
    }),
  });
  parts = partitionSessions(state.sessions);
  assert.deepEqual(parts.active.map((s) => s.session_id), ["s2", "s1"]);
  assert.deepEqual(parts.archived.map((s) => s.session_id), []);

  // Deleting s2 via global session.deleted switches activeSessionId to s1.
  state = reduceState(state, { type: "session.select", sessionId: "s2" });
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(5, "global", "session.deleted", 5000, { session_id: "s2" }),
  });
  assert.equal(state.sessions["s2"], undefined);
  assert.equal(state.activeSessionId, "s1");

  // directorySessionIds ignores sessions that were deleted in the same timeline batch.
  const listed = directorySessionIds(
    [
      makeEvt(1, "global", "session.listed", 100, { session_id: "s-del" }),
      makeEvt(2, "global", "session.deleted", 200, { session_id: "s-del" }),
      makeEvt(3, "global", "session.listed", 300, { session_id: "s-live" }),
    ],
    () => false,
  );
  assert.deepEqual(listed, ["s-live"]);
  assert.match(explainError("SESSION_BUSY"), /先停止/);
});
