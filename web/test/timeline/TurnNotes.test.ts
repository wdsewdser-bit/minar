import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { runTruncationReason, turnTruncation } from "../../src/features/runs/truncation.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { nextEvent, restartEvents, runEvent } from "../helpers/events.ts";
import { htmlOf } from "../helpers/html.ts";
import { sessionHtml, sessionWith } from "../helpers/timeline.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { ReplayTimeline } = await load("/test/replay/ReplayTimeline.tsx");

const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

test("a warning stands in the turn it belongs to", () => {
  const events: DurableEvent[] = [
    runEvent(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "第一问" }, ""),
    runEvent(2, "run.started", { input_ids: ["i1"] }, "r1"),
    runEvent(3, "run.finished", { status: "succeeded" }, "r1"),
    runEvent(4, "input.enqueued", { input_id: "i2", message_id: "u2", role: "user", text: "第二问" }, ""),
    runEvent(5, "run.started", { input_ids: ["i2"] }, "r2"),
    runEvent(
      6,
      "provider.warning",
      { code: "BACKEND_CONTEXT_RESET", message: "BACKEND_CONTEXT_RESET: 期望续接旧会话" },
      "r2",
    ),
    runEvent(7, "run.finished", { status: "succeeded" }, "r2"),
    runEvent(
      8,
      "context.bridge_auto_handoff_planned",
      { message: "A new window starts. A message within 5 seconds stops it." },
      "",
    ),
  ];
  const messages = [
    { message_id: "u1", role: "user", text: "第一问", created_at_ms: 100 },
    { message_id: "a1", role: "assistant", text: "第一答", created_at_ms: 200, run_id: "r1" },
    { message_id: "u2", role: "user", text: "第二问", created_at_ms: 300 },
    { message_id: "a2", role: "assistant", text: "第二答", created_at_ms: 400, run_id: "r2" },
  ];
  const html = renderToString(() => ReplayTimeline({ session: sessionWith(events, messages) }));
  const iQ1 = html.indexOf("第一问");
  const iA1 = html.indexOf("第一答");
  const iQ2 = html.indexOf("第二问");
  const iWarn = html.indexOf("BACKEND_CONTEXT_RESET: 期望续接旧会话");
  const iA2 = html.indexOf("第二答");
  const iUnscoped = html.indexOf("A new window starts. A message within 5 seconds stops it.");
  assert.ok(iQ1 >= 0 && iA1 > iQ1 && iQ2 > iA1 && iA2 > iQ2);
  assert.ok(iWarn > iQ2 && iWarn < iA2, "turn-scoped warning should render inside turn 2, not above history");
  assert.ok(iUnscoped > iA2, "unscoped notice should render at bottom after messages, not above history");
  assert.equal((html.match(/class="inline-alert"/g) ?? []).length, 2);
});

test("the reason of a failed turn is shown once", () => {
  const reason = "protocol error: HTTP 400 INVALID_ARGUMENT";
  const events: DurableEvent[] = [
    runEvent(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "the question" }, ""),
    runEvent(2, "run.started", { input_ids: ["i1"] }, "r1"),
    runEvent(3, "run.finished", { status: "failed", reason }, "r1"),
  ];
  const withFailureMsg = renderToString(() =>
    ReplayTimeline({
      session: sessionWith(events, [
        { message_id: "u1", role: "user", text: "the question", created_at_ms: 100 },
        {
          message_id: "a1",
          role: "assistant",
          text: "",
          status: "failed",
          failureReason: reason,
          created_at_ms: 200,
          run_id: "r1",
        },
      ]),
    }),
  );
  assert.equal((withFailureMsg.match(/class="inline-alert"/g) ?? []).length, 1);
  assert.doesNotMatch(withFailureMsg, /<summary>Original message<\/summary>/);
  assert.ok(withFailureMsg.indexOf("the question") < withFailureMsg.indexOf(reason));

  const withoutFailureMsg = renderToString(() =>
    ReplayTimeline({
      session: sessionWith(events, [{ message_id: "u1", role: "user", text: "the question", created_at_ms: 100 }]),
    }),
  );
  assert.equal((withoutFailureMsg.match(/class="inline-alert"/g) ?? []).length, 1);
  assert.ok(withoutFailureMsg.indexOf("the question") < withoutFailureMsg.indexOf(reason));
});

test("a warning stands above the steps of its turn, a failure below", () => {
  const events: DurableEvent[] = [
    runEvent(1, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "开始长任务" }, ""),
    runEvent(2, "run.started", { input_ids: ["i1"] }, "r1"),
    runEvent(3, "provider.warning", { code: "QUOTA_HIGH", message: "Subscription: 5-hour quota 90.0% used." }, "r1"),
    runEvent(4, "message.part", { message_id: "a1", kind: "text", text: "正在持续输出正文内容" }, "r1"),
    runEvent(5, "run.finished", { status: "failed", reason: "upstream timeout at end" }, "r1"),
  ];
  const html = renderToString(() =>
    ReplayTimeline({
      session: sessionWith(events, [{ message_id: "u1", role: "user", text: "开始长任务", created_at_ms: 100 }]),
    }),
  );
  const iWarn = html.indexOf("Subscription: 5-hour quota 90.0% used.");
  const iFlow = html.indexOf("正在持续输出正文内容");
  const iFail = html.indexOf("upstream timeout at end");
  assert.ok(
    iWarn >= 0 && iFlow > iWarn,
    "non-terminal warning should stay above turn-flow instead of hanging at bottom",
  );
  assert.ok(iFail > iFlow, "terminal run failure should render after turn-flow");
});

test("the last finished run of a turn says whether it was cut off", () => {
  assert.equal(runTruncationReason({ reason: "truncated", truncation: "max_tokens" }), "max_tokens");
  assert.equal(runTruncationReason({ reason: "truncated" }), "truncated", "a log from before the field");
  assert.equal(runTruncationReason({ reason: "succeeded", truncation: null }), null);
  assert.deepEqual(
    turnTruncation([
      runEvent(1, "run.finished", { reason: "succeeded" }, "r0"),
      runEvent(2, "run.finished", { reason: "truncated", truncation: "max_tokens" }, "r1"),
    ]),
    { runId: "r1", reason: "max_tokens" },
  );
  assert.equal(
    turnTruncation([
      runEvent(1, "run.finished", { reason: "truncated", truncation: "max_tokens" }, "r0"),
      runEvent(2, "run.finished", { reason: "succeeded" }, "r1"),
    ]),
    null,
    "only the last finish counts",
  );
});

test("a turn that was cut off offers to continue", () => {
  const events = [
    runEvent(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    runEvent(2, "run.started", { input_ids: ["i1"] }),
    runEvent(3, "message.part", { message_id: "m1", kind: "text", text: "写到一半" }),
    runEvent(4, "run.finished", { status: "succeeded", reason: "truncated", truncation: "max_tokens" }),
  ];
  const html = renderToString(() => ReplayTimeline({ session: sessionWith(events) }));
  assert.match(html, /class="turn-truncated"/);
  assert.match(html, /The answer was cut at the output limit/);
});

test("a blocker that the model reports is a state, not a failed message", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "Build it" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("message.finalized", { message_id: "u1", role: "user", text: "Build it" }, "r1"),
    nextEvent("run.finished", { status: "failed", reason: "needs_human: 缺少签名密钥；已检查环境。" }, "r1"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  assert.equal(session.activeRunId, null);
  const html = htmlOf(() =>
    MessageList({
      session,
      live: [],
      noProvider: false,
      waiting: null,
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
  assert.match(html, /class="inline-note" role="status">Needs your help: 缺少签名密钥；已检查环境。/);
  assert.equal(html.match(/Needs your help: /g)?.length, 1);
  assert.doesNotMatch(
    html,
    /Not sent\. See the error and try again|The answer arrived, but a later step failed: |needs_human/,
  );
});

test("safety retries and a confirmed block are notes in the timeline", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "Do it" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("message.finalized", { message_id: "u1", role: "user", text: "Do it" }, "r1"),
    nextEvent(
      "provider.warning",
      {
        code: "SAFETY_BLOCK_RETRY",
        message: "The reply was blocked by the safety classifier; that step was dropped and is tried again (attempt 1)",
      },
      "r1",
    ),
    nextEvent(
      "provider.warning",
      {
        code: "SAFETY_BLOCK_RETRY",
        message: "The reply was blocked by the safety classifier; it is tried again in a new window (attempt 2)",
      },
      "r1",
    ),
    nextEvent("run.finished", { status: "failed", reason: "safety_block: 请求涉及窃取凭据。" }, "r1"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  const html = htmlOf(() =>
    MessageList({
      session,
      live: [],
      noProvider: false,
      waiting: null,
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
  assert.match(html, /that step was dropped and is tried again \(attempt 1\)/);
  assert.match(html, /it is tried again in a new window \(attempt 2\)/);
  assert.match(html, /class="inline-note" role="status">Blocked, and the model confirms it: 请求涉及窃取凭据。/);
  assert.doesNotMatch(
    html,
    /Not sent\. See the error and try again|The answer arrived, but a later step failed: |safety_block/,
  );
});

test("safety retries that are used up show that the turn stopped", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "Do it" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("message.finalized", { message_id: "u1", role: "user", text: "Do it" }, "r1"),
    nextEvent(
      "provider.warning",
      { code: "SAFETY_BLOCK_RETRY_EXHAUSTED", message: "Blocked 4 times in a row; it is not tried again by itself" },
      "r1",
    ),
    nextEvent("run.finished", { status: "succeeded", reason: "succeeded" }, "r1"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  const html = htmlOf(() =>
    MessageList({
      session,
      live: [],
      noProvider: false,
      waiting: null,
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
  assert.match(html, /Blocked 4 times in a row; it is not tried again by itself/);
});

test("a report that failed says when it is tried again, until the next run starts", () => {
  restartEvents();
  const failed = [
    nextEvent("input.enqueued", {
      role: "system_notification",
      message_id: "card",
      input_id: "notice",
      text: "tests passed",
      notification: { kind: "bash", status: "succeeded" },
    }),
    nextEvent("run.started", { input_ids: ["notice"] }, "r1"),
    nextEvent(
      "run.finished",
      { status: "failed", reason: "connection reset", retry_at_ms: new Date(2026, 11, 25, 5, 38).getTime() },
      "r1",
    ),
  ];
  const waiting = sessionHtml(MessageList, failed, null);
  assert.match(waiting, /connection reset/);
  assert.match(waiting, /Tries again at .*05:38/);

  const nextTry = nextEvent("run.started", { input_ids: ["notice"] }, "r2");
  const retried = sessionHtml(MessageList, [...failed, nextTry], "r2");
  assert.match(retried, /tests passed/);
  assert.doesNotMatch(retried, /connection reset|Tries again at /, "the next try takes the place of the first");

  const question = nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "Are you there?" });
  const byUser = nextEvent("run.started", { input_ids: ["i1"] }, "r3");
  const answered = sessionHtml(MessageList, [...failed, question, byUser], "r3");
  assert.match(answered, /connection reset/, "the run of another message does not hide what failed");
  assert.doesNotMatch(answered, /Tries again at /);
});

test("a run cut short by a restart is not reported any more when its message runs again", () => {
  restartEvents();
  const reason = "Interrupted by a restart of the server; it can be tried again";
  const text = (message_id: string, words: string, run: string) =>
    nextEvent("message.part", { message_id, kind: "text", text: words }, run);
  const cut = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "Draw the sprites" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    text("m1", "Half of them are done.", "r1"),
    nextEvent("run.finished", { status: "cancelled", reason, retryable: true }, "r1"),
  ];
  const stopped = sessionHtml(MessageList, cut, null);
  assert.ok(stopped.indexOf(reason) > stopped.indexOf("Half of them are done."), "it says why the work stopped");

  // The server starts the run again after the restart, for the same message.
  const again = [...cut, nextEvent("run.started", { input_ids: ["i1"] }, "r2")];
  assert.doesNotMatch(sessionHtml(MessageList, again, "r2"), /restart of the server/);
  again.push(text("m2", "The rest is done.", "r2"), nextEvent("run.finished", { status: "succeeded" }, "r2"));
  const done = sessionHtml(MessageList, again, null);
  assert.ok(done.indexOf("The rest is done.") > done.indexOf("Half of them are done."));
  assert.doesNotMatch(done, /restart of the server/);
});

test("the end of the quota is one note and does not stop background output", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "original" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("message.finalized", { message_id: "m1", role: "assistant", text: "first fragment" }, "r1"),
    nextEvent("message.finalized", { message_id: "m2", role: "assistant", text: "second fragment" }, "r1"),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    nextEvent("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "running",
      background: true,
      call_id: "long",
      origin_run_id: "r1",
    }),
    nextEvent("run.finished", { status: "cancelled", reason: "quota_paused" }, "r1"),
    nextEvent("input.enqueued", { message_id: "u2", input_id: "i2", text: "second turn" }),
    nextEvent("run.started", { input_ids: ["i2"] }, "r2"),
    nextEvent("message.finalized", { message_id: "m3", role: "assistant", text: "normal stop" }, "r2"),
    nextEvent("run.finished", { status: "cancelled", reason: "user_cancelled" }, "r2"),
    nextEvent("input.enqueued", {
      role: "system_notification",
      message_id: "receipt",
      input_id: "i3",
      text: "daemon failed, exit code 1",
      notification: { kind: "daemon", status: "failed", exit_code: 1 },
    }),
  ];
  const html = sessionHtml(MessageList, events, null);
  assert.equal(html.match(/The earlier turn wrapped up because of the quota/g)?.length, 1);
  assert.equal(html.match(/Interrupted/g)?.length, 1, "only the manual stop retains its interruption badge");
  assert.match(html, /Running in the background/);
  assert.match(html, /daemon failed, exit code 1/);
  assert.match(html, /first fragment/);
  assert.match(html, /second fragment/);
  const pausedWithoutOutput = sessionHtml(MessageList, events.slice(0, 2).concat(events[6]!), null);
  assert.match(pausedWithoutOutput, /The earlier turn wrapped up because of the quota/);
});

test("assistant failure placeholder is not a reply and each failure is shown once", () => {
  const reason = "protocol error: Request blocked. (invalid_request_error)";
  const placeholder = "(The last turn failed and is not finished.)";
  for (const [name, text] of [
    ["empty", ""],
    ["placeholder", placeholder],
    ["real_partial", "Example partial text"],
  ]) {
    const events: DurableEvent[] = [
      runEvent(1, "input.enqueued", { input_id: "i", message_id: "u", role: "user", text: "test" }, ""),
      runEvent(2, "run.started", { input_ids: ["i"], model: "gpt-6.3-astra", thinking: "persistent" }),
      runEvent(3, "message.finalized", { message_id: "u", role: "user", text: "test", complete: true, finish: "stop" }),
      runEvent(4, "message.finalized", {
        message_id: "a",
        role: "assistant",
        text,
        complete: false,
        finish: "partial",
      }),
      runEvent(5, "run.finished", { status: "failed", reason }),
    ];
    let state = createInitialState();
    for (const event of events) state = reduceState(state, { type: "event.received", event });
    const html = sessionHtml(MessageList, events, null);
    const statuses = state.sessions.s.messages.filter((m) => m.failureReason).map((m) => m.role + "/" + m.status);
    assert.deepEqual(statuses, [name === "real_partial" ? "assistant/partial" : "user/failed"], name);
    assert.equal((html.match(/class="inline-alert"/g) ?? []).length, 1, name);
    assert.doesNotMatch(html, /The last turn failed and is not finished/);
    assert.equal(html.includes("Example partial text"), name === "real_partial");
  }
});

test("a tool result committed before failure is not labelled an unanswered retryable user input", () => {
  const reason = "protocol error: Request blocked. (invalid_request_error)";
  const events: DurableEvent[] = [
    runEvent(1, "input.enqueued", { input_id: "i", message_id: "u", role: "user", text: "test" }, ""),
    runEvent(2, "run.started", { input_ids: ["i"] }),
    runEvent(3, "message.finalized", { message_id: "u", role: "user", text: "test", complete: true, finish: "stop" }),
    runEvent(4, "tool.state", { call_id: "c", name: "run_code", state: "completed", output: "Saved file" }),
    runEvent(5, "message.finalized", {
      message_id: "t",
      role: "tool",
      text: "Saved file",
      complete: true,
      finish: "stop",
    }),
    runEvent(6, "message.finalized", {
      message_id: "a",
      role: "assistant",
      text: "(The last turn failed and is not finished.)",
      complete: false,
      finish: "partial",
    }),
    runEvent(7, "run.finished", { status: "failed", reason }),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  assert.deepEqual(
    state.sessions.s.messages.filter((m) => m.failureReason).map((m) => m.role + "/" + m.status),
    ["assistant/failed"],
  );
  const html = sessionHtml(MessageList, events, null);
  assert.equal((html.match(/class="inline-alert"/g) ?? []).length, 1);
  assert.match(html, /Saved file/);
});

test("a successful answer may literally quote the reserved failure sentence", () => {
  const text = "(The last turn failed and is not finished.)";
  const events = [
    runEvent(1, "message.finalized", { message_id: "a", role: "assistant", text, complete: true, finish: "stop" }),
    runEvent(2, "run.finished", { status: "succeeded" }),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  assert.equal(state.sessions.s.messages.find((m) => m.message_id === "a")?.text, text);
});
