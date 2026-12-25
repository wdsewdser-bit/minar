import assert from "node:assert/strict";
import { test } from "node:test";
import { explainError } from "../../src/lib/errors.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { backendNotices, createInitialState, NOTICE_LIMIT, runPhaseLabel } from "../../src/state/selectors.ts";
import { event } from "../helpers/events.ts";

const ev = (seq: string, type: string, data: Record<string, unknown>, run_id = "run-2") =>
  event(seq, type, data, { run_id });

test("what a failed self-check switched off is said live and in the replay", () => {
  const rewind = "The rewind check of Claude failed: no automatic rewind, only new windows; chat still works";
  const tail = "The check for removing trailing thinking failed: the transcript is kept as it is";
  const events = [
    ev("1", "provider.warning", { code: "REWIND_UNAVAILABLE_DEGRADED", message: rewind }),
    ev("2", "provider.warning", { code: "TAIL_STRIP_UNAVAILABLE_DEGRADED", message: tail }),
  ];
  assert.deepEqual(backendNotices(events), [rewind, tail]);
});

test("a quota warning says what the server arranged", () => {
  const message = "Subscription: 5-hour quota 90.1% used; the work wraps up now and wakes by itself after the reset.";
  const events = [ev("1", "provider.warning", { code: "QUOTA_HIGH", message })];
  assert.deepEqual(backendNotices(events).map(explainError), [message]);
});

test("normal news of AGY is no warning", () => {
  const events = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", { code: "AGY_HANDOFF_REBUILD", message: "AGY cannot rewind" }),
    ev("3", "provider.warning", { code: "AGY_STARTING", message: "The turn was handed to AGY" }),
    ev("4", "provider.warning", { code: "AGY_QUOTA_LOW", message: "quota low" }),
  ];
  assert.deepEqual(backendNotices(events), ["quota low"]);
});

test("the start of AGY is a phase in the status row until output comes or the run ends", () => {
  const started = [ev("1", "run.started", {}), ev("2", "provider.warning", { code: "AGY_STARTING" })];
  assert.match(runPhaseLabel(started, "run-2") ?? "", /AGY is starting/);
  assert.equal(runPhaseLabel(started, null), null);
  assert.equal(
    runPhaseLabel([...started, ev("3", "message.finalized", { message_id: "m", role: "assistant" })], "run-2"),
    null,
  );
  assert.match(
    runPhaseLabel([...started, ev("3", "message.finalized", { message_id: "u", role: "user" })], "run-2") ?? "",
    /AGY is starting/,
  );
  assert.equal(runPhaseLabel(started, "run-3"), null);
});

test("REWIND_RECOVERED is a phase in the status row, no lasting warning", () => {
  const coded = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "REWIND_RECOVERED",
      message: "A new Claude session starts with the folded context: no deliverable sealed native checkpoint",
    }),
  ];
  const uncoded = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", { message: "[REWIND_RECOVERED] Rebuilt Claude conversation with Squash context" }),
  ];
  assert.deepEqual(backendNotices(coded), []);
  assert.deepEqual(backendNotices(uncoded), []);
  assert.match(runPhaseLabel(coded, "run-2") ?? "", /The session was rebuilt with the earlier context/);
  assert.match(runPhaseLabel(uncoded, "run-2") ?? "", /The session was rebuilt with the earlier context/);
  assert.equal(runPhaseLabel(coded, "run-2", true), null);
  assert.equal(runPhaseLabel([...coded, ev("3", "message.part", { kind: "reasoning", text: "ok" })], "run-2"), null);
  assert.equal(runPhaseLabel(coded, null), null);
});

test("MODEL_SWITCH_CONTEXT_REBUILT is a phase in the status row, no lasting warning", () => {
  const switched = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "MODEL_SWITCH_CONTEXT_REBUILT",
      message: "Model changed: a separate native session was built from the public text",
    }),
  ];
  assert.deepEqual(backendNotices(switched), []);
  assert.match(runPhaseLabel(switched, "run-2") ?? "", /The model was changed and the session rebuilt/);
  assert.equal(runPhaseLabel(switched, "run-2", true), null);
  assert.equal(runPhaseLabel([...switched, ev("3", "message.part", { kind: "reasoning", text: "ok" })], "run-2"), null);
  assert.equal(runPhaseLabel(switched, null), null);
});

test("a planned rebuild of the context is only a phase, an unexpected reset still warns", () => {
  const rebuilt = (message: string) => ev("2", "provider.warning", { code: "BACKEND_CONTEXT_RESET", message });
  const normal = [
    ev("1", "run.started", {}),
    rebuilt("A new Claude session starts with the context so far (no rewind possible, or a new window)"),
    ev("3", "provider.warning", {
      code: "AGY_ROUTE_SWITCH",
      message: "Switched from the AGY CLI to the AGY gateway: earlier tools and thinking are now plain text",
    }),
    ev("4", "provider.warning", {
      code: "REWIND_SQUASH_SKIPPED",
      message: "The automatic squash was skipped: invalid argument: UNSAFE_REWIND_ANCHOR",
    }),
  ];
  const beforeVersion1 = rebuilt(
    "闪回不可用或抽骨换窗：新建 Claude 会话并带上下文前缀 / New Claude conversation with context prefix",
  );
  assert.deepEqual(backendNotices([normal[0], beforeVersion1]), []);
  assert.deepEqual(backendNotices(normal), []);
  assert.match(runPhaseLabel(normal.slice(0, 2), "run-2") ?? "", /A new session started with the context so far/);
  assert.match(runPhaseLabel(normal.slice(0, 3), "run-2") ?? "", /The AGY route was changed and the context rebuilt/);
  assert.equal(runPhaseLabel(normal.slice(0, 2), "run-2", true), null);
  assert.equal(
    runPhaseLabel([...normal.slice(0, 2), ev("5", "tool.state", { call_id: "c1", state: "running" })], "run-2"),
    null,
  );

  const unexpected = [
    ev("1", "run.started", {}),
    ev("2", "provider.warning", {
      code: "BACKEND_CONTEXT_RESET",
      message: "BACKEND_CONTEXT_RESET: the native session a was expected, but the backend uses b",
    }),
  ];
  assert.deepEqual(backendNotices(unexpected), [unexpected[1].data.message]);
});

test("an unknown error shows its own reason", () => {
  assert.equal(explainError("upstream said: model overloaded\nstack..."), "upstream said: model overloaded");
  assert.match(explainError(""), /The backend gave no details\. Check the provider, then try again if needed/);
});

test("the same notice is shown once", () => {
  let state = createInitialState();
  for (let i = 0; i < 20; i++) state = reduceState(state, { type: "notice.push", message: "WebSocket closed" });
  state = reduceState(state, { type: "notice.push", message: "other" });
  assert.deepEqual(state.notices, ["WebSocket closed", "other"]);
  state = reduceState(state, { type: "notice.clear", index: 0 });
  state = reduceState(state, { type: "notice.push", message: "WebSocket closed" });
  assert.deepEqual(state.notices, ["other", "WebSocket closed"]);
});

test("warnings from the log appear once and stay few on replay", () => {
  const warn = (id: number, message: string) => event(id, "provider.warning", { message });
  assert.deepEqual(backendNotices([warn(1, "same"), warn(2, "same")]), ["same"]);
  assert.deepEqual(backendNotices(Array.from({ length: 10 }, (_, i) => warn(i, String(i)))), ["5", "6", "7", "8", "9"]);
});

test("every way to a notice drops repeats and keeps the latest few", () => {
  let s = createInitialState();
  for (let i = 0; i < NOTICE_LIMIT * 2; i++) s = reduceState(s, { type: "notice.push", message: String(i) });
  for (let i = 0; i < 2; i++) {
    s = reduceState(s, { type: "permission.expired", permissionId: "expired" });
    s = reduceState(s, { type: "capability.unsupported", method: "unknown", message: "not available" });
  }
  assert.equal(s.notices.length, NOTICE_LIMIT);
  assert.deepEqual(s.notices.slice(-2), ["This request is no longer waiting", "not available"]);
  assert.ok(!s.notices.includes("0"));
});

test("an unsupported quota stays silent, another unsupported command is told", () => {
  const initial = createInitialState();
  const next = reduceState(initial, { type: "capability.unsupported", method: "usage.get" });
  assert.deepEqual(next.notices, initial.notices);
  assert.equal(next.connection.unsupportedMethods["usage.get"], true);
  const other = reduceState(initial, { type: "capability.unsupported", method: "turn.send" });
  assert.equal(other.notices.length, initial.notices.length + 1);
  const unknown = reduceState(initial, {
    type: "usage.updated",
    quotaBuckets: [{ quota_bucket_id: "agy:gemini", provider_id: "agy", label: "AGY", windows: [] }],
    cacheTtlRemainingMs: null,
    observedAtMs: 1,
  });
  assert.deepEqual(unknown.notices, initial.notices);
  assert.deepEqual(unknown.quotaBuckets["agy:gemini"].windows, []);
});

test("advice for the model is no warning for the user", () => {
  const events = ["hint", "urge", "force"].map((level, i) => ({
    event_id: String(i),
    stream_id: "session",
    seq: String(i + 1),
    gseq: String(i + 1),
    type: "context.handoff_advised",
    event_version: 1,
    at_ms: i,
    data: {
      level,
      source: "claude_sdk",
      message: "handoff " + level,
      current_usage_tokens: 503752,
      effective_limit: 256000,
    },
  }));
  assert.deepEqual(backendNotices(events), []);
  const runtime = events.map((e) => ({ ...e, data: { ...e.data, source: undefined } }));
  assert.deepEqual(backendNotices(runtime), ["handoff hint", "handoff urge", "handoff force"]);
});
