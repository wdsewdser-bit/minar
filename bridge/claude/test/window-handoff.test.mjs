import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { appendFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";

const selfCheckFn = async () => ({
  checked_at: 1,
  sdk: { available: true, resume_session_at_supported: true },
  cli: { available: false },
  rewind_available: true,
  preferred_transport: "sdk",
  warnings: [],
});
const usage = { input_tokens: 5, cache_creation_input_tokens: 100, cache_read_input_tokens: 200, output_tokens: 2 };
const server = (id) => ({ harness: { env: { HARNESS_MCP_TOKEN: "test", HARNESS_MCP_CATALOG: id } } });

const deferred = () => {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
};

const toolResultLine = (id) =>
  JSON.stringify({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: id, content: id }] } }) +
  "\n";

test("queued SDK input stops only at the completed batch and resumes after result on the same UUID", async () => {
  const dir = mkdtempSync(join(tmpdir(), "batch-transcript-"));
  const transcript_path = join(dir, "native.jsonl");
  // At hook time the transcript lags: only the first result has landed.
  writeFileSync(transcript_path, toolResultLine("one"));
  let landed = false;
  const beforeBatch = deferred(),
    finishBatch = deferred(),
    hookReturned = deferred(),
    finishResult = deferred();
  const requests = [],
    events = [];
  let waiting = false,
    polls = 0;
  const endpoint = http.createServer((req, res) => {
    polls++;
    assert.equal(req.headers["x-harness-mcp-token"], "test");
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ waiting }));
  });
  await new Promise((resolve) => endpoint.listen(0, "127.0.0.1", resolve));
  const input_boundary_endpoint = "http://127.0.0.1:" + endpoint.address().port;
  const native = "e4dbb679-0634-429c-97b1-a27c65df2607";
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    emitEvent: (e) => events.push(e),
    sdkQuery: ({ options }) =>
      (async function* () {
        const n = requests.push(options);
        yield { type: "system", subtype: "init", session_id: native };
        if (n === 1) {
          const ids = ["one", "two"];
          yield {
            type: "assistant",
            uuid: "uses",
            session_id: native,
            message: {
              id: "req-1",
              usage,
              content: ids.map((id) => ({ type: "tool_use", id, name: "Read", input: {} })),
            },
          };
          const result = (id) => ({
            type: "user",
            session_id: native,
            message: { content: [{ type: "tool_result", tool_use_id: id, content: id }] },
          });
          yield result(ids[0]);
          beforeBatch.resolve();
          await finishBatch.promise;
          yield result(ids[1]);
          assert.deepEqual(
            await options.hooks.PostToolBatch[0].hooks[0]({ session_id: native, agent_id: "child" }),
            {},
          );
          const decision = await options.hooks.PostToolBatch[0].hooks[0]({
            session_id: native,
            transcript_path,
            tool_calls: ids.map((tool_use_id) => ({ tool_use_id })),
          });
          hookReturned.resolve(decision);
          await finishResult.promise;
          yield {
            type: "result",
            subtype: "success",
            session_id: native,
            is_error: false,
            stop_reason: "tool_use",
            usage,
          };
          return;
        }
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          is_error: false,
          stop_reason: "end_turn",
          result: "next",
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "claude-haiku-5-5" });
    const first = await bridge.sendTurn({
      turn_id: "initial",
      prompt: "first",
      poll_quota: false,
      input_boundary_endpoint,
      mcp_servers: server("base"),
    });
    await beforeBatch.promise;
    assert.equal(polls, 0, "no boundary query between tool results");
    waiting = true;
    finishBatch.resolve();
    assert.equal((await hookReturned.promise).continue, false);
    assert.equal(events.filter((e) => e.event === "turn_completed").length, 0);
    assert.equal(requests.length, 1);
    finishResult.resolve();
    setTimeout(() => {
      landed = true;
      appendFileSync(transcript_path, toolResultLine("two"));
    }, 150);
    const summary = await first.completion;
    assert.equal(landed, true, "completion waits for the stopped batch to land in the transcript");
    assert.equal(events.filter((e) => e.event === "warning").length, 0);
    assert.equal(summary.batch_boundary_end, true);
    assert.equal(summary.is_error, false);
    const next = await bridge.sendTurn({
      turn_id: "following",
      session_id: native,
      prompt: "second",
      poll_quota: false,
    });
    assert.notEqual((await next.completion).batch_boundary_end, true);
    assert.equal(requests[1].resume, native);
    const resultFrames = events.filter((e) => e.event === "stream_message" && e.data.type === "user");
    assert.deepEqual(
      resultFrames.flatMap((e) => e.data.message.content.map((b) => b.tool_use_id)),
      ["one", "two"],
    );
    assert.equal(events.filter((e) => e.event === "turn_completed").length, 2);
  } finally {
    finishBatch.resolve();
    finishResult.resolve();
    await bridge.stop();
    await new Promise((resolve) => endpoint.close(resolve));
    rmSync(dir, { recursive: true, force: true });
  }
});

test("an unconfirmed stopped batch is reported explicitly instead of resuming silently", async () => {
  const endpoint = http.createServer((_req, res) => {
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ waiting: true }));
  });
  await new Promise((resolve) => endpoint.listen(0, "127.0.0.1", resolve));
  const events = [];
  const native = "5b0c4a52-7a43-4a55-9f53-6b0e2a0c6f11";
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 100,
    emitEvent: (e) => events.push(e),
    sdkQuery: ({ options }) =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: native };
        yield {
          type: "assistant",
          uuid: "use",
          session_id: native,
          message: { id: "req-1", usage, content: [{ type: "tool_use", id: "only", name: "Read", input: {} }] },
        };
        yield {
          type: "user",
          session_id: native,
          message: { content: [{ type: "tool_result", tool_use_id: "only", content: "x" }] },
        };
        const decision = await options.hooks.PostToolBatch[0].hooks[0]({
          session_id: native,
          transcript_path: join(tmpdir(), "missing-" + native + ".jsonl"),
          tool_calls: [{ tool_use_id: "only" }],
        });
        assert.equal(decision.continue, false);
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          is_error: false,
          stop_reason: "tool_use",
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "claude-haiku-5-5" });
    const turn = await bridge.sendTurn({
      turn_id: "only",
      prompt: "p",
      poll_quota: false,
      input_boundary_endpoint: "http://127.0.0.1:" + endpoint.address().port,
      mcp_servers: server("base"),
    });
    assert.equal((await turn.completion).batch_boundary_end, true);
    assert.deepEqual(
      events.filter((e) => e.event === "warning").map((e) => e.data?.code ?? e.code),
      ["BATCH_TRANSCRIPT_UNCONFIRMED"],
    );
  } finally {
    await bridge.stop();
    await new Promise((resolve) => endpoint.close(resolve));
  }
});

// What the real CLI sends when the connection drops behind a finished tool batch and a hook then stops it.
const CUT = "API Error: Connection lost mid-response. The response above may be incomplete.";
const cutNotice = (session_id) => ({
  type: "assistant",
  uuid: "cut",
  session_id,
  error: "server_error",
  message: {
    id: "synthetic-1",
    model: "<synthetic>",
    usage: { input_tokens: 0, output_tokens: 0 },
    content: [{ type: "text", text: CUT }],
  },
});
const cutResult = (session_id) => ({
  type: "result",
  subtype: "success",
  session_id,
  is_error: true,
  stop_reason: "tool_use",
  terminal_reason: "hook_stopped",
  result: CUT,
  usage,
});

for (const quota_run_id of [undefined, "quota-run"])
  test(
    "a stop behind a response cut off mid-stream still ends at the batch boundary" +
      (quota_run_id ? " (quota sampled)" : ""),
    async () => {
      const dir = mkdtempSync(join(tmpdir(), "cut-batch-"));
      const transcript_path = join(dir, "native.jsonl");
      writeFileSync(transcript_path, toolResultLine("only"));
      const endpoint = http.createServer((_req, res) => {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ waiting: true }));
      });
      await new Promise((resolve) => endpoint.listen(0, "127.0.0.1", resolve));
      const events = [];
      const native = "0d6c7a0e-2f0b-4d0e-8f3b-7f6f5a3c9d21";
      const bridge = new ClaudeBridgeSession({
        selfCheckFn,
        emitEvent: (e) => events.push(e),
        sdkQuery: ({ options }) =>
          (async function* () {
            yield { type: "system", subtype: "init", session_id: native };
            yield {
              type: "assistant",
              uuid: "use",
              session_id: native,
              message: { id: "req-1", usage, content: [{ type: "tool_use", id: "only", name: "Read", input: {} }] },
            };
            yield {
              type: "user",
              session_id: native,
              message: { content: [{ type: "tool_result", tool_use_id: "only", content: "x" }] },
            };
            yield cutNotice(native);
            assert.equal(
              (
                await options.hooks.PostToolBatch[0].hooks[0]({
                  session_id: native,
                  transcript_path,
                  tool_calls: [{ tool_use_id: "only" }],
                })
              ).continue,
              false,
            );
            yield cutResult(native);
            throw Error("Claude Code returned an error result: " + CUT);
          })(),
      });
      try {
        await bridge.initialize({ model: "claude-haiku-5-5" });
        const turn = await bridge.sendTurn({
          turn_id: "only",
          prompt: "p",
          poll_quota: Boolean(quota_run_id),
          quota_run_id,
          input_boundary_endpoint: "http://127.0.0.1:" + endpoint.address().port,
          mcp_servers: server("base"),
        });
        const summary = await turn.completion;
        assert.equal(summary.batch_boundary_end, true);
        assert.equal(summary.is_error, false);
        assert.deepEqual(
          events.filter((e) => e.event === "error"),
          [],
        );
        const result = events.find((e) => e.event === "stream_message" && e.data.type === "result").data;
        assert.deepEqual([result.is_error, result.harness_batch_boundary_end], [false, true]);
        assert.doesNotMatch(JSON.stringify(result), /API Error/, "the notice is not the answer of the turn");
      } finally {
        await bridge.stop();
        await new Promise((resolve) => endpoint.close(resolve));
        rmSync(dir, { recursive: true, force: true });
      }
    },
  );

const pixel = { type: "image", source: { type: "base64", media_type: "image/png", data: "aW1hZ2U=" } };
async function exercise({
  failCandidate = false,
  rejectCommit = false,
  enabled = true,
  limit = 1000,
  retryHard = false,
  automatic = false,
  exhausted = false,
  resumed: resumedOpt = false,
  safety = false,
  resumeInputTokens,
  ledgerRejected,
  switchRejected,
  withImage = false,
  cutAtHandoff = false,
  inputPrompt,
  systemPrompt = "Prefix bytes\n\n固定",
  commitBodyLimit = Infinity,
  teamText,
  declined,
} = {}) {
  const resumed = resumedOpt || safety;
  const calls = [],
    ops = [],
    events = [];
  const teamOps = [],
    candidatePrompts = [],
    ordinaryPrompts = [];
  let sentThrough = 0,
    executionCount = 0;
  let committed = false;
  const endpoint = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const raw = Buffer.concat(chunks);
    const args = JSON.parse(raw.toString("utf8"));
    if (req.url === "/team") {
      assert.equal(req.headers["x-harness-mcp-token"], "test");
      teamOps.push(args);
      if (args.op === "sent") sentThrough = args.through;
      const offer =
        ["offer", "offer_window"].includes(args.op) && !sentThrough && teamText ? { through: 9, text: teamText } : {};
      res.writeHead(200, { "Content-Type": "application/json" });
      return res.end(JSON.stringify(offer));
    }
    assert.equal(req.headers["x-harness-window-nonce"], "private");
    ops.push(args);
    if (args.op === "commit" && raw.length > commitBodyLimit) {
      res.writeHead(413, { "Content-Type": "text/plain" });
      res.end("Failed to buffer the request body: length limit exceeded");
      return;
    }
    if (rejectCommit && args.op === "commit") {
      res.writeHead(409, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ error: "stale candidate" }));
      return;
    }
    const data =
      declined && ["prepare_safety", "prepare_auto"].includes(args.op)
        ? declined
        : ledgerRejected && args.op === "prepare"
          ? { switch: false, ledger_rejected: ledgerRejected }
          : switchRejected && args.op === "prepare"
            ? { switch: false, switch_rejected: switchRejected }
            : exhausted && args.op === "prepare"
              ? { switch: false, budget_exhausted: true }
              : args.op === "prepare" ||
                  args.op === "prepare_auto" ||
                  args.op === "prepare_resume" ||
                  args.op === "prepare_safety"
                ? {
                    switch: args.op === "prepare_auto" || args.native === "old-native",
                    token: "proposal-1",
                    old: "old-native",
                    limit_tokens: limit,
                    forced: retryHard && ops.some((op) => op.op === "failed"),
                    prompt: automatic
                      ? "已换窗。只做账本中的 next_step，不要重做已完成的工作。"
                      : "Continue, earlier action already completed",
                  }
                : args.op === "commit"
                  ? { committed: (committed = true) }
                  : { ok: true };
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify(data));
  });
  await new Promise((resolve) => endpoint.listen(0, "127.0.0.1", resolve));
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 1,
    emitEvent: (e) => events.push(e),
    transcriptResolver:
      resumeInputTokens === undefined ? undefined : () => assert.fail("host usage must bypass transcript resolution"),
    sdkQuery: ({ options, prompt }) =>
      (async function* () {
        const idx = calls.push(options);
        const fresh = resumed ? idx === 1 : automatic || idx === 2 || idx === 4;
        const id = fresh ? "new-native" : "old-native";
        if (fresh) {
          const { value } = await prompt[Symbol.asyncIterator]().next();
          candidatePrompts.push(value.message.content);
          if (withImage && teamText === undefined)
            assert.deepEqual(value.message.content, [
              {
                type: "text",
                text: automatic
                  ? "已换窗。只做账本中的 next_step，不要重做已完成的工作。"
                  : "Continue, earlier action already completed",
              },
              pixel,
            ]);
          if (teamText !== undefined)
            assert.equal(sentThrough, 0, "queueing the SDK prompt does not acknowledge delivery");
        } else if (inputPrompt) {
          ordinaryPrompts.push((await prompt[Symbol.asyncIterator]().next()).value.message.content);
        }
        if (failCandidate && (automatic || idx === (resumed ? 1 : 2))) throw Error("candidate startup failed");
        yield { type: "system", subtype: "init", session_id: id };
        const requestUsage = idx === 3 && retryHard ? { ...usage, input_tokens: limit } : usage;
        const usedTool = !automatic && !resumed && (idx === 1 || (idx === 3 && retryHard));
        const message = {
          id: "model-" + idx,
          model: "claude-haiku-5-5",
          usage: requestUsage,
          content: usedTool
            ? [{ type: "tool_use", id: "old-tool-" + idx, name: "mcp__harness__run_code", input: {} }]
            : [{ type: "text", text: "DONE" }],
        };
        yield { type: "stream_event", session_id: id, event: { type: "message_start", message } };
        yield { type: "assistant", session_id: id, uuid: "uuid-" + idx, message };
        if (fresh && teamText !== undefined) {
          // A cut with no successful candidate never consumes an offer. A successful
          // one must not inject that same offer again at its first completed batch.
          assert.equal(sentThrough, teamText ? 9 : 0);
          assert.deepEqual(
            await options.hooks.PostToolBatch[0].hooks[0]({
              session_id: id,
              tool_calls: [{ tool_use_id: "synthetic-tool" }],
            }),
            {},
          );
        }
        if (usedTool) {
          if (enabled) await options.hooks.PreToolUse[0].hooks[0]({ session_id: id });
          executionCount++;
          yield {
            type: "user",
            session_id: id,
            message: { content: [{ type: "tool_result", tool_use_id: "old-tool-" + idx, content: "action complete" }] },
          };
          const decision = await options.hooks.PostToolBatch[0].hooks[0]({ session_id: id });
          if (ledgerRejected || switchRejected) {
            assert.deepEqual(decision, {
              hookSpecificOutput: {
                hookEventName: "PostToolBatch",
                additionalContext: ledgerRejected || switchRejected,
              },
            });
          } else if (enabled) {
            assert.equal(decision.continue, false);
            if (cutAtHandoff) {
              yield cutNotice(id);
              yield cutResult(id);
              throw Error("Claude Code returned an error result: " + CUT);
            }
            yield {
              type: "result",
              subtype: "success",
              session_id: id,
              is_error: false,
              stop_reason: "tool_use",
              usage,
            };
            return;
          }
        } else if (fresh) {
          assert.equal(committed, true, "candidate frames must be gated by a durable ACK");
        }
        yield {
          type: "result",
          subtype: "success",
          session_id: id,
          is_error: false,
          stop_reason: "end_turn",
          result: "DONE",
          usage,
        };
      })(),
  });
  const config = mkdtempSync(join(tmpdir(), "resume-config-"));
  const project = join(config, "projects", config.replace(/[^a-zA-Z0-9]/g, "-"));
  if (resumed && !safety && resumeInputTokens === undefined) {
    mkdirSync(project, { recursive: true });
    const row = (type, extra) =>
      JSON.stringify({ type, message: { id: "old", model: "claude-haiku-5-5", usage }, ...extra }) + "\n";
    writeFileSync(
      join(project, "old-native.jsonl"),
      "prefix outside scan budget ".repeat(350_000) +
        "\n" +
        row("assistant", { padding: "中".repeat(40_000) }) +
        row("assistant", { isSidechain: true, message: { id: "side", usage: { input_tokens: 1 } } }) +
        row("user") +
        'partial "usage"',
    );
  }
  try {
    await bridge.initialize({
      model: "claude-haiku-5-5",
      cwd: config,
      ...(automatic || resumed ? { session_id: "old-native" } : {}),
    });
    const turn = await bridge.sendTurn({
      turn_id: "one-run",
      prompt: inputPrompt ?? (withImage ? [{ type: "text", text: "Initial request" }, pixel] : "Initial request"),
      system_prompt: systemPrompt,
      poll_quota: false,
      mcp_servers: server("base"),
      ...(teamText === undefined
        ? {}
        : { team_updates_endpoint: "http://127.0.0.1:" + endpoint.address().port + "/team" }),
      ...(resumed ? { env: { CLAUDE_CONFIG_DIR: config } } : {}),
      ...(enabled
        ? {
            context_handoff: {
              endpoint: "http://127.0.0.1:" + endpoint.address().port,
              nonce: "private",
              catalog_id: "sdk",
              after_turn: automatic,
              on_resume: resumedOpt,
              safety_switch: safety,
              resume_input_tokens: resumeInputTokens,
            },
          }
        : {}),
    });
    if (declined) {
      const error = await turn.completion.then(
        () => null,
        (err) => err,
      );
      return { calls, ops, events, error };
    }
    if (automatic && failCandidate) {
      await assert.rejects(turn.completion, { code: "AUTO_HANDOFF_FAILED" });
      return { calls, ops, events };
    }
    if (safety && (failCandidate || rejectCommit)) {
      await assert.rejects(turn.completion, { code: "SAFETY_HANDOFF_FAILED" });
      return { calls, ops, events };
    }
    if (limit <= 305 && !retryHard) {
      await assert.rejects(turn.completion, (e) => e.code === "HANDOFF_PREFIX_TOO_LARGE");
      assert.equal(
        ops.some((op) => op.op === "commit"),
        false,
      );
      assert.equal(ops.find((op) => op.op === "failed")?.continuing_old_window, false);
      assert.equal(calls.length, 2);
      return { calls, ops, events };
    }
    const summary = await turn.completion;
    assert.equal(summary.turn_id, "one-run");
    if (!exhausted) assert.equal(summary.result_text, "DONE");
    assert.equal(events.filter((e) => e.event === "turn_started").length, 1);
    assert.equal(events.filter((e) => e.event === "turn_completed").length, 1);
    assert.equal(events.filter((e) => e.event === "stream_message" && e.data.type === "result").length, 1);
    assert.equal(executionCount, automatic || resumed ? 0 : retryHard ? 2 : 1);
    return { calls, ops, events, summary, teamOps, candidatePrompts, ordinaryPrompts };
  } finally {
    await bridge.stop();
    rmSync(config, { recursive: true, force: true });
    endpoint.closeAllConnections();
    await new Promise((resolve) => endpoint.close(resolve));
  }
}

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
  await exercise({ limit: 305 });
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
  const { calls, ops } = await exercise({ automatic: true, failCandidate: true });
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
    const { calls, events, error } = await exercise({ ...mode, declined: { switch: false, reason } });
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
  const { events } = await exercise({ safety: true, declined: { switch: false } });
  const { data } = events.find((e) => e.event === "error");
  assert.match(data.message, /Reason: not reported by the Harness\./);
  assert.equal("reason" in data.details, false);
});

test("a failed safety-switch candidate never falls back to the safety-blocked old window", async () => {
  for (const mode of [{ failCandidate: true }, { rejectCommit: true }]) {
    const { calls, ops, events } = await exercise({ safety: true, ...mode });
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
  assert.deepEqual(Object.keys(calls[0].hooks), ["PostToolBatch"]);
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
  await new Promise((resolve) => endpoint.listen(0, "127.0.0.1", resolve));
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
      context_handoff: { endpoint: "http://127.0.0.1:" + endpoint.address().port, nonce: "private", catalog_id: "sdk" },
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
          endpoint: "http://127.0.0.1:" + endpoint.address().port,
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

test("candidate commit carries only UTF-8 text size and number of submitted images", async () => {
  const { ops } = await exercise({ automatic: true, withImage: true });
  const metric = ops.find((op) => op.op === "commit").first_sdk_request;
  assert.deepEqual(metric, {
    text_utf8_bytes: Buffer.byteLength("已换窗。只做账本中的 next_step，不要重做已完成的工作。"),
    image_count: 1,
  });
});

const textBlock = (text) => ({ type: "text", text });
const request = textBlock("Original request, replaced by the prepared handoff");
const continuation = textBlock("Continue, earlier action already completed");
const previous = textBlock("[Image from an earlier message, not part of this one]");
const toolShot = (path) =>
  textBlock(`[Image produced by the assistant's tools earlier, not sent by the user: ${path}]`);

test("rollover keeps every image origin and original position, not duplicate pixel blocks", async () => {
  // The provider combines a request with optional origin labels and image blocks.
  const second = { ...pixel, source: { ...pixel.source, data: "c2Vjb25k" } };
  const inputPrompt = [
    request,
    previous,
    pixel,
    toolShot("甲.png"),
    structuredClone(pixel),
    toolShot("乙.png"),
    second,
    toolShot("丙.png"),
    structuredClone(second),
  ];
  const before = structuredClone(inputPrompt);
  const teamText = "[Team updates]\n已有结论 🧪";
  const run = await exercise({ inputPrompt, teamText });
  assert.deepEqual(run.ordinaryPrompts, [before]);
  assert.deepEqual(inputPrompt, before);
  const references = [
    previous,
    textBlock("[Original image #1]"),
    pixel,
    toolShot("甲.png"),
    textBlock("[Original image #2: same bytes as #1]"),
    toolShot("乙.png"),
    textBlock("[Original image #3]"),
    second,
    toolShot("丙.png"),
    textBlock("[Original image #4: same bytes as #3]"),
  ];
  assert.deepEqual(run.candidatePrompts, [[continuation, ...references, textBlock("\n\n" + teamText)]]);
  const referenceBytes = references.reduce((n, block) => n + Buffer.byteLength(block.text ?? ""), 0);
  const teamBytes = Buffer.byteLength("\n\n" + teamText);
  assert.deepEqual(run.ops.find((op) => op.op === "commit").first_sdk_request, {
    text_utf8_bytes: Buffer.byteLength(continuation.text) + referenceBytes + teamBytes,
    image_count: 2,
    image_reference_bytes: referenceBytes,
    team_bytes: teamBytes,
  });
});

test("resumed child keeps history, tool and current image slots; failed resume sends the original turn", async () => {
  const inputPrompt = [request, previous, pixel, toolShot("duplicate.png"), pixel, pixel];
  const options = { inputPrompt, resumed: true, resumeInputTokens: 1000 };
  const run = await exercise(options);
  assert.deepEqual(run.candidatePrompts, [
    [
      continuation,
      previous,
      textBlock("[Original image #1]"),
      pixel,
      toolShot("duplicate.png"),
      textBlock("[Original image #2: same bytes as #1]"),
      textBlock("[Original image #3: same bytes as #1]"),
    ],
  ]);
  assert.equal(run.ops.find((op) => op.op === "commit").first_sdk_request.image_count, 1);
  const failed = await exercise({ ...options, failCandidate: true });
  assert.deepEqual(failed.ordinaryPrompts, [inputPrompt]);
  assert.deepEqual(failed.candidatePrompts, run.candidatePrompts);
});

test("handoff retains unique origins, mismatched MIME and unknown image metadata verbatim", async () => {
  const attachments = [
    previous,
    pixel,
    { ...pixel, source: { ...pixel.source, media_type: "image/jpeg" } },
    { ...pixel, caption: "specific meaning" },
    { ...pixel, source: { ...pixel.source, extra: "must remain" } },
  ];
  const run = await exercise({ inputPrompt: [request, ...attachments], automatic: true });
  assert.deepEqual(run.candidatePrompts[0].slice(1), attachments);
  const metrics = run.ops.find((op) => op.op === "commit").first_sdk_request;
  assert.equal(metrics.image_count, 4);
  assert.equal(metrics.image_reference_bytes, Buffer.byteLength(previous.text));
});

test("image-only input keeps the first image and recreates references exactly once per candidate", async () => {
  const run = await exercise({ inputPrompt: [pixel, pixel], failCandidate: true, retryHard: true });
  const expected = [
    continuation,
    textBlock("[Original image #1]"),
    pixel,
    textBlock("[Original image #2: same bytes as #1]"),
  ];
  assert.deepEqual(run.candidatePrompts, [expected, expected]);
  assert.deepEqual(run.ordinaryPrompts[0], [pixel, pixel]);
});

test("commit keeps optional metrics at 2 MiB and drops only metrics one byte over", async () => {
  const cap = 2 * 1024 * 1024;
  const first_sdk_request = {
    text_utf8_bytes: Buffer.byteLength("已换窗。只做账本中的 next_step，不要重做已完成的工作。"),
    image_count: 0,
  };
  const wire = (system_prompt) => ({
    op: "commit",
    native: "new-native",
    token: "proposal-1",
    system_prompt,
    first_sdk_request,
  });
  const bytes = (body) => Buffer.byteLength(JSON.stringify(body), "utf8");
  // Multi-byte and escaping characters make JS string length differ from wire bytes.
  const prefix = '中💡"\n';
  const atLimit = prefix + "x".repeat(cap - bytes(wire(prefix)));
  for (const over of [0, 1]) {
    const systemPrompt = atLimit + "x".repeat(over);
    assert.equal(bytes(wire(systemPrompt)), cap + over);
    const { ops } = await exercise({ automatic: true, systemPrompt, commitBodyLimit: cap });
    const commits = ops.filter((op) => op.op === "commit");
    assert.equal(commits.length, 1);
    const expected = wire(systemPrompt);
    if (over) delete expected.first_sdk_request;
    assert.deepEqual(commits[0], expected);
  }
});

test("rollover appends the pending team offer once; empty mailbox leaves original first request unchanged", async () => {
  const marker = "[Team updates]\n接口使用 UTF-8 🧪";
  const plain = await exercise({ withImage: true });
  const empty = await exercise({ withImage: true, teamText: "" });
  const offered = await exercise({ withImage: true, teamText: marker });
  assert.deepEqual(empty.candidatePrompts, plain.candidatePrompts);
  assert.deepEqual(offered.candidatePrompts, [[...plain.candidatePrompts[0], { type: "text", text: "\n\n" + marker }]]);
  const sent = offered.teamOps;
  assert.deepEqual(sent, [{ op: "offer_window" }, { op: "sent", through: 9 }, { op: "offer" }]);
  const commit = (run) => run.ops.find((op) => op.op === "commit");
  assert.equal(commit(offered).system_prompt, commit(plain).system_prompt);
  assert.deepEqual(commit(empty).first_sdk_request, commit(plain).first_sdk_request);
  const suffix = Buffer.byteLength("\n\n" + marker);
  assert.deepEqual(commit(offered).first_sdk_request, {
    image_count: 1,
    team_bytes: suffix,
    text_utf8_bytes: commit(plain).first_sdk_request.text_utf8_bytes + suffix,
  });
});

test("startup failure re-offers the update on the next candidate, not on the old resumed prompt", async () => {
  const marker = "[Team updates]\nFollow the published synthetic contract.";
  const run = await exercise({ failCandidate: true, retryHard: true, teamText: marker });
  assert.deepEqual(run.teamOps, [
    { op: "offer_window" },
    { op: "offer_window" },
    { op: "sent", through: 9 },
    { op: "offer" },
  ]);
  assert.equal(run.candidatePrompts.length, 2);
  assert.deepEqual(run.candidatePrompts[0], run.candidatePrompts[1]);
  assert.equal(JSON.stringify(run.candidatePrompts[1]).split(marker.split("\n")[1]).length, 2);
});

test("rejected activation does not consume an offer even when the model answered", async () => {
  const run = await exercise({ rejectCommit: true, teamText: "[Team updates]\nSynthetic decision" });
  assert.deepEqual(run.teamOps, [{ op: "offer_window" }]);
});

test("a boundary veto tells the model why its requested context switch was cancelled", async () => {
  const { calls, ops, events } = await exercise({ switchRejected: "Context switch cancelled: new work pending" });
  assert.equal(calls.length, 1);
  assert.ok(ops.some((op) => op.op === "prepare"));
  assert.ok(!ops.some((op) => op.op === "commit"));
  assert.ok(!events.some((e) => e.event === "window_handoff"));
});
