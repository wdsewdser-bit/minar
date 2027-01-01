// When a turn changes to a new context window, and what happens when that fails.

import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import http from "node:http";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { listen } from "../../test/listen.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { exercise, failedTurn, selfCheckFn, server, usage } from "./window-fixture.mjs";

test("exhausted delegation stops at the tool boundary and retains the latest cache baseline", async () => {
  const { calls, ops, events, summary } = await exercise({ exhausted: true });
  assert.equal(calls.length, 1);
  assert.equal(
    ops.some((op) => op.op === "commit"),
    false,
  );
  assert.equal(
    events.some((e) => e.event === "window_handoff"),
    false,
  );
  assert.equal(summary.session_id, "old-native");
  assert.equal(summary.batch_boundary_end, true);
  assert.equal(summary.cache_baseline_available, true);
});

test("a failed ledger batch informs the model without stopping the old native conversation", async () => {
  const { calls, ops, events } = await exercise({ ledgerRejected: "Fix ledger_append and retry context(action:new)." });
  assert.equal(calls.length, 1);
  assert.equal(ops.filter((op) => op.op === "prepare").length, 1);
  assert.equal(
    ops.some((op) => op.op === "commit"),
    false,
  );
  assert.equal(
    events.some((e) => e.event === "window_handoff"),
    false,
  );
});

test("SDK window stops after a tool batch and continues one run in a fresh native session", async () => {
  const { calls, ops, events, summary } = await exercise();
  assert.equal(calls.length, 2);
  assert.equal(calls[1].resume, undefined);
  assert.equal(calls[1].mcpServers.harness.env.HARNESS_MCP_CATALOG, "sdk");
  assert.deepEqual(
    ops.filter((op) => op.op === "observe").map((op) => [op.native, op.tokens]),
    [
      ["old-native", 305],
      ["new-native", 305],
    ],
  );
  assert.equal(events.filter((e) => e.event === "window_handoff").length, 1);
  assert.equal(summary.session_id, "new-native");
  assert.equal(ops.find((op) => op.op === "commit").system_prompt, calls[1].systemPrompt);
  const result = events.find((e) => e.event === "stream_message" && e.data.type === "result");
  assert.equal(result.data.usage.input_tokens, 10);
  assert.deepEqual(
    events.filter((e) => e.event === "window_usage").map((e) => e.data.usage),
    [usage],
  );
});

test("new window replaces old tower with the host standing prefix and persists the exact new prefix", async () => {
  const systemPrompt = "Standing rules\n\nOLD_TOWER";
  const candidateSystemPrompt = "Standing rules";
  const { calls, ops, candidatePrompts } = await exercise({ systemPrompt, candidateSystemPrompt });
  assert.equal(calls[0].systemPrompt, systemPrompt);
  assert.equal(calls[1].systemPrompt, candidateSystemPrompt);
  assert.equal(ops.find((op) => op.op === "commit").system_prompt, candidateSystemPrompt);
  assert.ok(candidatePrompts[0].length > 0);
});

test("a rejected new prefix never changes the old native window on fallback", async () => {
  const systemPrompt = "Standing rules\n\nOLD_TOWER";
  const candidateSystemPrompt = "Standing rules";
  const { calls, summary } = await exercise({ systemPrompt, candidateSystemPrompt, rejectCommit: true });
  assert.equal(calls[0].systemPrompt, systemPrompt);
  assert.equal(calls[1].systemPrompt, candidateSystemPrompt);
  assert.equal(calls[2].systemPrompt, systemPrompt);
  assert.equal(summary.session_id, "old-native");
});

test("after A-to-B commits, a rejected B-to-C resumes B with B's prefix and no repeated tools", async () => {
  const systemPrompt = "Standing rules\n\nOLD_TOWER";
  const candidateSystemPrompt = "Standing rules";
  const { calls, ops, summary, toolRuns } = await exercise({
    systemPrompt,
    candidateSystemPrompt,
    secondCandidateFailure: true,
  });
  assert.deepEqual(
    calls.map((call) => call.systemPrompt),
    [systemPrompt, candidateSystemPrompt, candidateSystemPrompt, candidateSystemPrompt],
  );
  assert.equal(calls[3].resume, "new-native");
  assert.equal(summary.session_id, "new-native");
  assert.equal(toolRuns, 2);
  assert.equal(ops.filter((op) => op.op === "commit").length, 1);
});

test("a handoff stop behind a response cut off mid-stream still opens the new window", async () => {
  const { calls, ops, events, summary } = await exercise({ cutAtHandoff: true });
  assert.equal(calls.length, 2);
  assert.equal(calls[1].resume, undefined);
  assert.deepEqual(
    ops.map((op) => op.op),
    ["enabled", "observe", "prepare", "commit", "observe", "complete"],
  );
  assert.equal(events.filter((e) => e.event === "window_handoff").length, 1);
  assert.deepEqual(
    events.filter((e) => e.event === "error"),
    [],
  );
  assert.equal(summary.session_id, "new-native");
  assert.equal(summary.is_error, false);
});

test("a rejected candidate is metered without exposing its tool or text frames", async () => {
  const { calls, events, summary } = await exercise({ rejectCommit: true });
  assert.equal(calls.length, 3);
  assert.equal(summary.session_id, "old-native");
  assert.equal(
    events.some(
      (e) => e.event === "window_handoff" || (e.event === "stream_message" && e.data.session_id === "new-native"),
    ),
    false,
  );
  const checkpoints = events.filter((e) => e.event === "window_usage").map((e) => e.data);
  assert.deepEqual(checkpoints, [{ usage }, { usage, rejected_candidate: true }]);
  assert.deepEqual(
    events.find((e) => e.event === "stream_message" && e.data.type === "result").data.harness_window_result_usage,
    usage,
  );
  assert.equal(summary.usage.resultUsage.input, 15);
});

test("failed window candidate resumes the old native session without replaying completed tools", async () => {
  const { calls, ops, events, summary } = await exercise({ failCandidate: true });
  assert.equal(calls.length, 3);
  assert.equal(calls[2].resume, "old-native");
  assert.equal(
    events.some((e) => e.event === "window_handoff"),
    false,
  );
  assert.equal(ops.find((op) => op.op === "failed").continuing_old_window, true);
  assert.equal(summary.session_id, "old-native");
});

test("candidate at the hard limit is rejected before activation and ends the run explicitly", async () => {
  const { calls, ops, error } = await failedTurn({ limit: 305 });
  assert.equal(error.code, "HANDOFF_PREFIX_TOO_LARGE");
  assert.equal(calls.length, 2);
  assert.equal(
    ops.some((op) => op.op === "commit"),
    false,
  );
  assert.equal(ops.find((op) => op.op === "failed")?.continuing_old_window, false);
});

test("a tool of the new window waits until the host has activated that window", async () => {
  const { earlyTool } = await exercise({ earlyTool: true });
  assert.deepEqual(await earlyTool, { answer: {}, activated: true });
  const rejected = await exercise({ earlyTool: true, rejectCommit: true });
  const { answer } = await rejected.earlyTool;
  assert.equal(answer.hookSpecificOutput.permissionDecision, "deny");
});

test("a lost answer to the activation is asked for again, and the third one ends the turn", async () => {
  const commits = (run) => run.ops.filter((op) => op.op === "commit").length;
  const run = await exercise({ lostCommits: 2 });
  assert.equal(commits(run), 3);
  assert.equal(run.summary.session_id, "new-native");
  assert.equal(run.events.filter((e) => e.event === "window_handoff").length, 1);
  // The host may have activated the new window. The old one must not go on beside it.
  const lost = await failedTurn({ lostCommits: 3 });
  assert.equal(commits(lost), 3);
  assert.equal(lost.calls.length, 2);
  assert.equal(lost.error.code, "HANDOFF_COMMIT_UNCERTAIN");
  assert.equal(lost.ops.find((op) => op.op === "failed").continuing_old_window, false);
});

test("a failed requested switch does not disable a later hard-limit switch", async () => {
  const { calls, ops, summary } = await exercise({ failCandidate: true, retryHard: true });
  assert.equal(calls.length, 4);
  assert.equal(calls[2].resume, "old-native");
  assert.equal(calls[3].resume, undefined);
  assert.equal(ops.filter((op) => op.op === "prepare").length, 2);
  assert.equal(summary.session_id, "new-native");
});

test("a completed-turn wake starts in a fresh candidate without first resuming the old window", async () => {
  const { calls, ops, events, summary } = await exercise({ automatic: true });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].resume, undefined);
  assert.deepEqual(
    ops.map((op) => op.op),
    ["enabled", "prepare_auto", "commit", "observe", "complete"],
  );
  assert.equal(events.filter((e) => e.event === "window_handoff").length, 1);
  assert.equal(summary.session_id, "new-native");
});

test("a completed-turn candidate failure does not send the continuation to the old window", async () => {
  const { calls, ops, error } = await failedTurn({ automatic: true, failCandidate: true });
  assert.equal(error.code, "AUTO_HANDOFF_FAILED");
  assert.equal(calls.length, 1);
  assert.equal(ops.find((op) => op.op === "failed")?.continuing_old_window, false);
  assert.equal(
    ops.some((op) => op.op === "commit"),
    false,
  );
});

test("an oversized resumed child switches before its first request", async () => {
  const { calls, ops, summary } = await exercise({ resumed: true });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].resume, undefined);
  assert.deepEqual(
    ops.map((op) => op.op),
    ["enabled", "prepare_resume", "commit", "observe", "complete"],
  );
  assert.equal(ops[1].native, "old-native");
  assert.equal(ops[1].tokens, 305);
  assert.equal(summary.session_id, "new-native");
});

test("a safety block switches to a fresh window before the first request and never resumes the old one", async () => {
  const { calls, ops, summary } = await exercise({ safety: true });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].resume, undefined);
  assert.deepEqual(
    ops.map((op) => op.op),
    ["enabled", "prepare_safety", "commit", "observe", "complete"],
  );
  assert.equal(ops[1].native, "old-native");
  assert.equal(summary.session_id, "new-native");
});

test("a declined safety or automatic switch reports why instead of a bare failure", async () => {
  const reason =
    "unsettled job(s) still active: job-bash-01a29429-4295-7000-8000-000000000429 (foreground/non-durable)";
  for (const [mode, code] of [
    [{ safety: true }, "SAFETY_HANDOFF_UNAVAILABLE"],
    [{ automatic: true }, "AUTO_HANDOFF_SKIPPED"],
  ]) {
    const { calls, events, error } = await failedTurn({ ...mode, declined: { switch: false, reason } });
    assert.equal(calls.length, 0, "the old window must not be resumed");
    assert.equal(error.code, code);
    const { data } = events.find((e) => e.event === "error");
    assert.equal(data.code, code);
    assert.equal(data.details.reason, reason);
    assert.match(data.message, /Reason: unsettled job\(s\) still active: job-bash \(foreground\/non-durable\)\./);
    // classify_claude_error reads any "429" as a rate limit; a job id must not park the run on a quota wait.
    assert.doesNotMatch(data.message, /429/);
  }
  // Hosts older than the reason field answer only {switch:false}.
  const { events } = await failedTurn({ safety: true, declined: { switch: false } });
  const { data } = events.find((e) => e.event === "error");
  assert.match(data.message, /Reason: not reported by the Harness\./);
  assert.equal("reason" in data.details, false);
});

test("a failed safety-switch candidate never falls back to the safety-blocked old window", async () => {
  for (const mode of [{ failCandidate: true }, { rejectCommit: true }]) {
    const { calls, ops, events, error } = await failedTurn({ safety: true, ...mode });
    assert.equal(error.code, "SAFETY_HANDOFF_FAILED");
    assert.equal(calls.length, 1, "must never retry in old safety-blocked window");
    assert.equal(calls[0].resume, undefined);
    assert.equal(ops.find((op) => op.op === "failed")?.continuing_old_window, false);
    assert.equal(
      events.some((e) => e.event === "window_handoff"),
      false,
    );
  }
});

test("resume forwards host usage and does not resolve a transcript when it is known", async () => {
  const { ops, summary } = await exercise({ resumed: true, resumeInputTokens: 777 });
  assert.equal(ops.find((op) => op.op === "prepare_resume").tokens, 777);
  assert.equal(summary.session_id, "new-native");
});

test("a failed resume switch sends the original turn to the old window", async () => {
  const { calls, ops, summary } = await exercise({ resumed: true, failCandidate: true });
  assert.equal(calls.length, 2);
  assert.equal(calls[1].resume, "old-native");
  assert.equal(ops.find((op) => op.op === "failed").continuing_old_window, true);
  assert.equal(summary.session_id, "old-native");
});

test("disabled in-turn handoff retains the original query and MCP catalog with only the input batch hook", async () => {
  const { calls, ops } = await exercise({ enabled: false });
  assert.equal(calls.length, 1);
  assert.deepEqual(Object.keys(calls[0].hooks), ["PostToolUse", "PostToolBatch"]);
  assert.deepEqual(await calls[0].hooks.PostToolBatch[0].hooks[0]({ session_id: "old-native" }), {});
  assert.equal(calls[0].mcpServers.harness.env.HARNESS_MCP_CATALOG, "base");
  assert.deepEqual(ops, []);
});

test("CLI fallback records degradation without switching or updating the CLI catalog", async () => {
  const ops = [],
    events = [];
  let args;
  const endpoint = http.createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    ops.push(JSON.parse(raw).op);
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end('{"ok":true}');
  });
  const hostUrl = await listen(endpoint);
  const bridge = new ClaudeBridgeSession({
    emitEvent: (e) => events.push(e),
    selfCheckFn: async () => ({
      ...(await selfCheckFn()),
      sdk: { available: false },
      cli: { available: true },
      preferred_transport: "cli",
    }),
    sdkQuery: () => {
      assert.fail("CLI fallback must not open an SDK query");
    },
    cliSpawn: (_, nativeArgs) => {
      args = nativeArgs;
      const child = new EventEmitter();
      child.stdin = new PassThrough();
      child.stdout = new PassThrough();
      child.stderr = new PassThrough();
      child.kill = () => true;
      setImmediate(() => {
        child.stdout.write(
          JSON.stringify({
            type: "result",
            subtype: "success",
            session_id: "cli-native",
            is_error: false,
            stop_reason: "end_turn",
            result: "CLI DONE",
            usage,
          }) + "\n",
        );
        child.emit("close", 0, null);
      });
      return child;
    },
  });
  try {
    await bridge.initialize({ model: "claude-haiku-5-5" });
    const turn = await bridge.sendTurn({
      prompt: "Test",
      mcp_servers: server("base"),
      mcp_config_path: "/base-catalog.json",
      context_handoff: { endpoint: hostUrl, nonce: "private", catalog_id: "sdk" },
    });
    assert.equal((await turn.completion).result_text, "CLI DONE");
    assert(args.includes("/base-catalog.json"));
    assert.deepEqual(ops, ["degraded"]);
    assert(events.some((e) => e.event === "warning" && e.data.code === "IN_TURN_HANDOFF_UNAVAILABLE"));
    assert(!events.some((e) => e.event === "window_handoff"));
    const before = args;
    await assert.rejects(
      bridge.sendTurn({
        prompt: "Automatic continuation",
        mcp_servers: server("base"),
        context_handoff: {
          endpoint: hostUrl,
          nonce: "private",
          catalog_id: "sdk",
          after_turn: true,
        },
      }),
      { code: "AUTO_HANDOFF_UNAVAILABLE" },
    );
    assert.equal(args, before, "automatic continuation must not spawn a CLI query");
  } finally {
    await bridge.stop();
    endpoint.closeAllConnections();
    await new Promise((resolve) => endpoint.close(resolve));
  }
});

test("a boundary veto tells the model why its requested context switch was cancelled", async () => {
  const { calls, ops, events } = await exercise({ switchRejected: "Context switch cancelled: new work pending" });
  assert.equal(calls.length, 1);
  assert.ok(ops.some((op) => op.op === "prepare"));
  assert.ok(!ops.some((op) => op.op === "commit"));
  assert.ok(!events.some((e) => e.event === "window_handoff"));
});
