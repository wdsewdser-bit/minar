import assert from "node:assert/strict";
import { test } from "node:test";
import {
  formatThinkingTokensHint,
  idleBackgroundNote,
  liveThinkingProgress,
  runActivity,
  waitingSinceMs,
} from "../../src/features/runs/runStatus.ts";
import { mergeSubagentItems } from "../../src/features/subagents/subagentPoll.ts";
import { splitSubagents } from "../../src/features/subagents/subagents.ts";
import { explainError } from "../../src/lib/errors.ts";
import { formatElapsed } from "../../src/lib/format/time.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState, latestLiveBlockSeq, runPhaseLabel } from "../../src/state/selectors.ts";
import type { SubagentItem } from "../../src/types.ts";
import { event, nextEvent, restartEvents } from "../helpers/events.ts";
import { htmlOf } from "../helpers/html.ts";
import { noticesOf } from "../helpers/notices.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const ev = (seq: number, type: string, data: Record<string, unknown>) => event(seq, type, data, { run_id: "r" });

const { load } = await ssrServer();

const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

test("only the user's message is marked failed when no reply was delivered", () => {
  let s = createInitialState();
  const reason = "tool loop: same call failed 8 times: bad input";
  for (const event of [
    ev(1, "message.finalized", { message_id: "u", role: "user", text: "run commands" }),
    ev(2, "message.finalized", { message_id: "a", role: "assistant", text: "", complete: false }),
    ev(3, "run.finished", { status: "failed", reason }),
  ])
    s = reduceState(s, { type: "event.received", event });
  assert.deepEqual(
    s.sessions.s.messages
      .filter((m) => m.status === "failed" || m.status === "partial" || m.failureReason)
      .map((m) => [m.message_id, m.status, m.failureReason]),
    [["u", "failed", reason]],
  );
});

test("queued and failed borrowed turn reasons remain visible", () => {
  const events = [
    ev(1, "provider.warning", { code: "SLUMP_GUARD_QUEUED", message: "下一完整回合" }),
    ev(2, "provider.warning", { code: "SLUMP_GUARD_FALLBACK", message: "恢复原档，原因" }),
  ];
  assert.deepEqual(noticesOf(events), ["下一完整回合", "恢复原档，原因"]);
});

test("provider retry phase is visible mid-turn, excluded from alert banner, and clears on live or durable output", () => {
  const retryMsg = "上游响应超时，正在重试（第 1/2 次） / Retrying (1/2)";
  const retry2Msg = "上游响应超时，正在重试（第 2/2 次） / Retrying (2/2)";
  const events = [
    ev(1, "run.started", {}),
    ev(2, "message.part", { kind: "reasoning", text: "step1" }),
    ev(3, "tool.state", { call_id: "c1", name: "run_code", state: "succeeded" }),
    ev(100, "provider.warning", { code: "PROVIDER_RETRYING", attempt: 1, max_retries: 2, message: retryMsg }),
  ];
  assert.deepEqual(noticesOf(events), []);
  assert.equal(runPhaseLabel(events, "r", true), retryMsg);
  assert.equal(runPhaseLabel(events, "r", true, "3"), retryMsg);
  assert.equal(runActivity(events, "r").lastOutputAtMs, 3);

  // Live output arriving after PROVIDER_RETRYING immediately clears the retry pill
  let s = createInitialState();
  for (const event of events) s = reduceState(s, { type: "event.received", event });
  // Stale live block from before retry (simulate by emitting output at an earlier seq first)
  let sBefore = createInitialState();
  for (const event of events.slice(0, 3)) sBefore = reduceState(sBefore, { type: "event.received", event });
  sBefore = reduceState(sBefore, {
    type: "stream.snapshot",
    block: { session_id: "s", message_id: "m1", rev: "1", text: "", reasoning: "step1 thinking" },
  });
  sBefore = reduceState(sBefore, { type: "event.received", event: events[3] });
  const liveBefore = Object.values(sBefore.sessions.s.liveBlocks);
  assert.equal(
    runPhaseLabel(sBefore.sessions.s.events, "r", liveBefore.length > 0, latestLiveBlockSeq(liveBefore)),
    retryMsg,
  );

  // Once retry succeeds and live reasoning resumes, the retry phase clears even before message.part commits
  const sResumed = reduceState(sBefore, {
    type: "stream.snapshot",
    block: { session_id: "s", message_id: "m1", rev: "2", text: "", reasoning: "step2 thinking" },
  });
  const liveAfter = Object.values(sResumed.sessions.s.liveBlocks);
  assert.equal(
    runPhaseLabel(sResumed.sessions.s.events, "r", liveAfter.length > 0, latestLiveBlockSeq(liveAfter)),
    null,
  );

  // A subsequent retry warning re-displays the retry pill until newer output arrives
  const sRetry2 = reduceState(sResumed, {
    type: "event.received",
    event: ev(101, "provider.warning", { code: "PROVIDER_RETRYING", attempt: 2, max_retries: 2, message: retry2Msg }),
  });
  assert.equal(
    runPhaseLabel(
      sRetry2.sessions.s.events,
      "r",
      liveAfter.length > 0,
      latestLiveBlockSeq(Object.values(sRetry2.sessions.s.liveBlocks)),
    ),
    retry2Msg,
  );

  const afterOutput = [...events, ev(101, "message.part", { kind: "reasoning", text: "resumed" })];
  assert.equal(runPhaseLabel(afterOutput, "r", true), null);
});

test("the wait for a sent message ends with its run, even when the browser clock is ahead", () => {
  const before = [ev(1, "run.started", {}), ev(2, "run.finished", { status: "succeeded" })];
  // The server stamps events with 1 to 9. The browser sent at 5000, far ahead of the server clock.
  const sent = { atMs: 5000, afterSeq: "2" };
  assert.equal(waitingSinceMs(before, null, sent), 5000);

  const started = { ...ev(4, "run.started", {}), run_id: "r2" };
  assert.equal(waitingSinceMs([...before, started], "r2", sent), 4);

  const finished = { ...ev(9, "run.finished", { status: "succeeded" }), run_id: "r2" };
  assert.equal(waitingSinceMs([...before, started, finished], null, sent), null);
});

test("a browser clock that is behind still shows the wait for a sent message", () => {
  const before = [ev(1000, "run.started", {}), ev(2000, "run.finished", { status: "succeeded" })];
  assert.equal(waitingSinceMs(before, null, { atMs: 5, afterSeq: "2000" }), 5);
  assert.equal(waitingSinceMs(before, null), null);
  assert.equal(waitingSinceMs([], null, { atMs: 5, afterSeq: "0" }), 5);
});

test("a run whose start is not loaded falls back to the send of this page", () => {
  assert.equal(waitingSinceMs([ev(7, "message.part", { text: "x" })], "r9", { atMs: 5, afterSeq: "6" }), 5);
  assert.equal(waitingSinceMs([ev(7, "message.part", { text: "x" })], "r9"), null);
});

test("live thinking_tokens updates status hint, heartbeat timestamp, and clears when text arrives", () => {
  let s = createInitialState();
  s = reduceState(s, { type: "event.received", event: ev(1, "run.started", {}) });
  s = reduceState(s, {
    type: "stream.snapshot",
    block: {
      session_id: "s",
      message_id: "m1",
      rev: "1",
      text: "",
      reasoning: "",
      thinking_tokens: 8400,
      updated_at_ms: 5000,
    },
  });
  const live1 = Object.values(s.sessions.s.liveBlocks);
  assert.deepEqual(liveThinkingProgress(live1), { thinkingTokens: 8400, lastLiveAtMs: 5000 });
  assert.equal(formatThinkingTokensHint("Thinking", 8400), " · about 8,400 tokens");
  assert.equal(formatThinkingTokensHint("Writing the answer", 8400), "");
  assert.equal(formatThinkingTokensHint("Running Shell", 8400), "");

  // When text starts streaming and thinking_tokens is cleared, hint disappears
  s = reduceState(s, {
    type: "stream.snapshot",
    block: {
      session_id: "s",
      message_id: "m1",
      rev: "2",
      text: "result",
      reasoning: "",
      thinking_tokens: undefined,
      updated_at_ms: 6000,
    },
  });
  const live2 = Object.values(s.sessions.s.liveBlocks);
  assert.deepEqual(liveThinkingProgress(live2), { thinkingTokens: null, lastLiveAtMs: 6000 });
});

test("tools without a run id count for the run that started", () => {
  restartEvents();
  const base = [nextEvent("run.started", { input_ids: [] }, "r1", 100)];
  const tool = nextEvent("tool.state", { call_id: "c1", name: "run_code", state: "running" }, undefined, 200);
  assert.match(runActivity([...base, tool], "r1").activity, /^Running run_code/);
  const sub = nextEvent("tool.state", { call_id: "c2", name: "subagent", state: "running" }, undefined, 210);
  assert.equal(runActivity([...base, sub], "r1").activity, "Waiting for subagents");
  const settled = nextEvent("tool.state", { call_id: "c1", name: "run_code", state: "completed" }, undefined, 300);
  const think = nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "嗯" }, "r1", 400);
  const r = runActivity([...base, tool, settled, think], "r1");
  assert.equal(r.activity, "Thinking");
  assert.equal(r.lastOutputAtMs, 400);
  assert.equal(runActivity([], "r1").lastOutputAtMs, null);
  assert.equal(formatElapsed(1705), "28 min 25 s");
  assert.equal(idleBackgroundNote(false, 9), "Idle · 9 subagents work in the background");
  assert.equal(idleBackgroundNote(true, 9), null);
});

test("between its tools a run thinks, whatever runs in the background", () => {
  restartEvents();
  const events = [
    nextEvent("run.started", { input_ids: [] }, "r-back", 100),
    nextEvent("job.changed", { job_id: "j1", state: "running" }, undefined, 110),
    nextEvent("tool.state", { call_id: "c1", name: "subagent", state: "running" }, undefined, 200),
    nextEvent("tool.state", { call_id: "c1", name: "subagent", state: "completed" }, undefined, 300),
  ];
  assert.equal(runActivity(events, "r-back").activity, "Thinking");
});

test("a model that counts thinking tokens after a text thinks, and does not write", () => {
  restartEvents();
  const events = [
    nextEvent("run.started", { input_ids: [] }, "r-again", 100),
    nextEvent("message.part", { message_id: "m", kind: "text", text: "先看日志。" }, "r-again", 200),
  ];
  assert.equal(runActivity(events, "r-again").activity, "Writing the answer");
  assert.equal(runActivity(events, "r-again", true).activity, "Thinking");
});

test("keepalive and usage events do not count as output", () => {
  restartEvents();
  const events = [
    nextEvent("run.started", { input_ids: [] }, "r-wait", 100),
    nextEvent("message.part", { message_id: "m", kind: "text", text: "等到点" }, "r-wait", 200),
    nextEvent("cache.keepalive", { child_session_id: "s-subagent-1" }, undefined, 900),
    nextEvent("usage.recorded", {}, undefined, 950),
    nextEvent("context.usage", {}, "r-wait", 960),
  ];
  assert.equal(runActivity(events, "r-wait").lastOutputAtMs, 200);
  const next = nextEvent("tool.state", { call_id: "c1", name: "run_code", state: "running" }, undefined, 1000);
  assert.equal(runActivity([...events, next], "r-wait").lastOutputAtMs, 1000);
});

test("subagents in the background count while the session is idle", () => {
  const items = mergeSubagentItems(
    [{ child_id: "c1", call_id: "k1", state: "running", background: true, child_session: true } as SubagentItem],
    [],
    true,
  );
  assert.equal(splitSubagents(items).running.length, 1);
});

test("an idle session with subagents in the background says so", () => {
  const html = htmlOf(() =>
    MessageList({
      session: null,
      live: [],
      noProvider: false,
      waiting: null,
      idleNote: "Idle · 9 subagents work in the background",
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
  assert.match(html, /Idle · 9 subagents work in the background/);
});

for (const late of [false, true])
  test("only the last reply shows the run failure; out of order " + late, () => {
    let s = createInitialState();
    const input = ev(1, "message.finalized", { message_id: "u", role: "user", text: "run commands" });
    const earlier = ev(2, "message.finalized", { message_id: "a1", role: "assistant", text: "trying" });
    const reply = ev(3, "message.finalized", {
      message_id: "a2",
      role: "assistant",
      text: "exit code 3",
      complete: false,
    });
    const reason = "transport error reasoning_extraction";
    const finish = ev(4, "run.finished", { status: "failed", reason });
    for (const event of late ? [input, finish, reply, earlier] : [input, earlier, reply, finish]) {
      s = reduceState(s, { type: "event.received", event });
    }
    const messages = s.sessions.s.messages;
    assert.deepEqual(
      messages
        .filter((m) => m.status === "failed" || m.status === "partial" || m.failureReason)
        .map((m) => [m.message_id, m.status, m.failureReason]),
      [["a2", "partial", reason]],
    );
    assert.doesNotMatch(
      explainError(reason),
      /The connection was lost or took too long\. Check the network and the provider, then try again/,
    );
  });
