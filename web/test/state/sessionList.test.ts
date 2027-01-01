import assert from "node:assert/strict";
import test from "node:test";
import { explainError } from "../../src/lib/errors.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState, partitionSessions, sortSessions } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";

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

test("lightweight directory deltas preserve background run dots, activity and title without loading history", () => {
  let state = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [
      { session_id: "open", seq: "8", last_event_gseq: "8", last_active_at_ms: 4000 },
      {
        session_id: "background",
        title: "Idle",
        seq: "1",
        last_event_gseq: "1",
        last_active_at_ms: 1000,
        active_run_id: null,
      },
    ],
  });
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [
      {
        session_id: "background",
        title: "Started",
        seq: "2",
        last_event_gseq: "9",
        last_active_at_ms: 5000,
        active_run_id: "run-1",
      },
    ],
  });
  assert.equal(state.activeSessionId, "open");
  assert.equal(partitionSessions(state.sessions).active[0].session_id, "background");
  assert.equal(state.sessions.background.activeRunId, "run-1");
  assert.equal(state.sessions.background.lastEventGseq, "9");
  assert.deepEqual(state.sessions.background.events, []);
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [{ session_id: "background", title: "Stale", last_event_gseq: "1", active_run_id: null }],
  });
  assert.equal(state.sessions.background.activeRunId, "run-1");
  assert.equal(state.sessions.background.title, "Started");
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [{ session_id: "background", last_event_gseq: "10", last_active_at_ms: 6000, active_run_id: null }],
  });
  assert.equal(state.sessions.background.activeRunId, null);
  assert.equal(state.sessions.background.lastEventGseq, "10");
});

test("the open session takes its run from its own log, also when the directory is ahead of it", () => {
  const directory = (state: ReturnType<typeof createInitialState>, gseq: string, run: string | null) =>
    reduceState(state, {
      type: "session.directory_synced",
      items: ["open", "background"].map((session_id) => ({ session_id, last_event_gseq: gseq, active_run_id: run })),
    });
  const run = (gseq: number, sid: string, type: string, id: string) =>
    ({ type: "event.received", event: makeEvt(gseq, sid, type, gseq * 1000, { run_id: id }) }) as const;
  const runs = (state: ReturnType<typeof createInitialState>) =>
    ["open", "background"].map((sid) => state.sessions[sid].activeRunId);

  let state = reduceState(directory(createInitialState(), "1", null), { type: "session.select", sessionId: "open" });
  // The log on the page begins after the start of this run, so only the directory knows of it.
  state = directory(state, "2", "long-run");
  assert.deepEqual(runs(state), ["long-run", "long-run"]);

  for (const sid of ["open", "background"]) state = reduceState(state, run(3, sid, "run.started", "run-1"));
  state = directory(state, "9", "run-2");
  assert.deepEqual(runs(state), ["run-1", "run-2"], "the log of a session that is not open does not go on");
  state = directory(state, "9", null);
  assert.deepEqual(runs(state), ["run-1", null]);

  state = reduceState(state, run(8, "open", "run.finished", "run-1"));
  assert.equal(state.sessions.open.activeRunId, null);
  state = reduceState(state, run(9, "open", "run.started", "run-2"));
  assert.equal(state.sessions.open.activeRunId, "run-2");
});

test("Ultra syncs from the directory and session events, including false", () => {
  let state = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [{ session_id: "ultra", seq: "2", last_event_gseq: "2", ultra: true }],
  });
  assert.equal(state.sessions.ultra.ultra, true);
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(3, "ultra", "session.changed", 3000, { patch: { ultra: false } }),
  });
  assert.equal(state.sessions.ultra.ultra, false);
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [{ session_id: "ultra", seq: "2", last_event_gseq: "2", ultra: true }],
  });
  assert.equal(state.sessions.ultra.ultra, false);
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "1",
    baseline: {
      subscriptionKey: "ultra",
      cutGseq: "3",
      sessionIds: ["ultra"],
      liveBlocks: [],
      timeline: [makeEvt(2, "ultra", "session.changed", 2000, { patch: { ultra: true } })],
    },
  });
  assert.equal(state.sessions.ultra.ultra, false);
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(4, "new", "session.created", 4000, { ultra: true }),
  });
  assert.equal(state.sessions.new.ultra, true);
});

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
  assert.deepEqual(
    parts.active.map((s) => s.session_id),
    ["s1"],
  );
  assert.deepEqual(
    parts.archived.map((s) => s.session_id),
    ["s2"],
  );

  // Unarchive s2 restores it to active list on top.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(4, "s2", "session.changed", 4000, {
      session_id: "s2",
      patch: { archived: false },
    }),
  });
  parts = partitionSessions(state.sessions);
  assert.deepEqual(
    parts.active.map((s) => s.session_id),
    ["s2", "s1"],
  );
  assert.deepEqual(
    parts.archived.map((s) => s.session_id),
    [],
  );

  // Deleting s2 via global session.deleted switches activeSessionId to s1.
  state = reduceState(state, { type: "session.select", sessionId: "s2" });
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(5, "global", "session.deleted", 5000, { session_id: "s2" }),
  });
  assert.equal(state.sessions.s2, undefined);
  assert.equal(state.activeSessionId, "s1");

  assert.match(
    explainError("SESSION_BUSY"),
    /The session is still running\. Stop it, wait until it has ended, then try again/,
  );
  assert.match(explainError("turn.send: SESSION_ARCHIVED"), /Take it out of the archive/);
});

import { buildCreateSessionParams, shortWorkspaceLabel, workspaceOptionLabel } from "../../src/state/selectors.ts";

test("buildCreateSessionParams supports existing workspace selection and manual path validation", () => {
  const existing = buildCreateSessionParams({
    mode: "existing",
    selectedWorkspaceId: "default",
    customWorkspacePath: "",
    title: "",
    defaultTitle: "Session 1",
    baselineTier: "med",
  });
  assert.equal(existing.ok, true);
  if (existing.ok) {
    assert.equal(existing.params.workspace_id, "default");
    assert.equal(existing.params.workspace_path, undefined);
    assert.equal(existing.params.title, "Session 1");
  }

  const emptyCustom = buildCreateSessionParams({
    mode: "custom",
    selectedWorkspaceId: "default",
    customWorkspacePath: "   ",
    title: "My Repo",
    defaultTitle: "Session 2",
    baselineTier: "med",
  });
  assert.equal(emptyCustom.ok, false);

  const validCustom = buildCreateSessionParams({
    mode: "custom",
    selectedWorkspaceId: "default",
    customWorkspacePath: " D:/Projects/repo ",
    title: "My Repo",
    defaultTitle: "Session 2",
    baselineTier: "low",
  });
  assert.equal(validCustom.ok, true);
  if (validCustom.ok) {
    assert.equal(validCustom.params.workspace_id, "D:/Projects/repo");
    assert.equal(validCustom.params.workspace_path, "D:/Projects/repo");
    assert.equal(validCustom.params.title, "My Repo");
  }

  assert.equal(shortWorkspaceLabel("D:\\Projects\\my-app\\"), "my-app");
  assert.equal(shortWorkspaceLabel("default"), "default");
  assert.match(
    explainError("session.create: WORKSPACE_PATH_INVALID"),
    /The working directory does not exist or is not a folder\. Check the path, then try again/,
  );
});

test("workspaceOptionLabel marks missing directories instead of hiding them", () => {
  assert.equal(
    workspaceOptionLabel({ workspace_id: "default", path_display: "default" }),
    "default (the default directory)",
  );
  assert.equal(
    workspaceOptionLabel({ workspace_id: "D:/Projects/repo", path_display: "D:/Projects/repo", exists: true }),
    "D:/Projects/repo",
  );
  assert.equal(
    workspaceOptionLabel({ workspace_id: "D:/Gone", path_display: "D:/Gone", exists: false }),
    "D:/Gone (does not exist)",
  );
});

test("session.directory_synced and session.created store workspaces and session workspace paths", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [
      {
        session_id: "s1",
        workspace_id: "D:/Projects/repo",
        workspace_path: "D:/Projects/repo",
        title: "Repo",
        seq: "1",
        last_active_at_ms: 1000,
      },
    ],
    workspaces: [
      { workspace_id: "default", path_display: "default" },
      { workspace_id: "D:/Projects/repo", path_display: "D:/Projects/repo" },
    ],
  });
  assert.equal(state.workspaces.length, 2);
  assert.equal(state.sessions.s1.workspacePath, "D:/Projects/repo");

  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(2, "s2", "session.created", 2000, {
      session_id: "s2",
      workspace_id: "D:/Other",
      workspace_path: "D:/Other",
      title: "Other",
    }),
  });
  assert.equal(state.sessions.s2.workspaceId, "D:/Other");
  assert.equal(state.sessions.s2.workspacePath, "D:/Other");
});

test("sidebar order follows the user's last message, not assistant streaming", () => {
  let state = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [
      { session_id: "a", seq: "1", last_event_gseq: "1", last_active_at_ms: 100, last_user_at_ms: 100 },
      { session_id: "b", seq: "2", last_event_gseq: "2", last_active_at_ms: 200, last_user_at_ms: 200 },
    ],
  });
  assert.deepEqual(
    sortSessions(Object.values(state.sessions)).map((s) => s.session_id),
    ["b", "a"],
  );
  // Assistant output in a must not move it up.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(3, "a", "message.finalized", 900, { message_id: "m1", role: "assistant" }),
  } as never);
  assert.equal(state.sessions.a.lastActivityAtMs, 900);
  assert.deepEqual(
    sortSessions(Object.values(state.sessions)).map((s) => s.session_id),
    ["b", "a"],
  );
  // System notifications do not count.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(4, "a", "input.enqueued", 950, { input_id: "n", role: "system_notification" }),
  } as never);
  assert.deepEqual(
    sortSessions(Object.values(state.sessions)).map((s) => s.session_id),
    ["b", "a"],
  );
  // A user message moves a to the top.
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(5, "a", "input.enqueued", 1000, { input_id: "u", message_id: "u" }),
  } as never);
  assert.equal(state.sessions.a.lastUserAtMs, 1000);
  assert.deepEqual(
    sortSessions(Object.values(state.sessions)).map((s) => s.session_id),
    ["a", "b"],
  );
});

test("opening a long conversation with a bounded baseline preserves the directory sort time", () => {
  let state = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [
      { session_id: "newer", last_user_at_ms: 4000, last_active_at_ms: 4000, last_event_gseq: "4" },
      { session_id: "long", last_user_at_ms: 1000, last_active_at_ms: 9000, last_event_gseq: "9" },
    ],
  });
  const order = () => partitionSessions(state.sessions).active.map((s) => s.session_id);
  assert.deepEqual(order(), ["newer", "long"]);
  state = reduceState(state, { type: "session.select", sessionId: "long" });
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "epoch",
    baseline: {
      subscriptionKey: "long",
      cutGseq: "9",
      sessionIds: ["long"],
      historyBeforeSeq: "7",
      liveBlocks: [],
      timeline: [makeEvt(9, "long", "message.finalized", 9000, { message_id: "m", role: "assistant", text: "late progress" })],
    },
  });
  assert.equal(state.activeSessionId, "long");
  assert.equal(state.sessions.long.lastUserAtMs, 1000);
  assert.equal(state.sessions.long.lastActivityAtMs, 9000);
  assert.deepEqual(order(), ["newer", "long"]);
  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(10, "long", "input.enqueued", 10000, { message_id: "next", role: "user", text: "continue" }),
  });
  assert.deepEqual(order(), ["long", "newer"], "actual new user input still moves the session");
});
