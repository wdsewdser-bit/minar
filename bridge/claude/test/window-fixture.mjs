// One turn of the bridge whose context window is replaced: a scripted Claude and the endpoint of the host.

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { listen } from "../../test/listen.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

export const selfCheckFn = async () => ({
  checked_at: 1,
  sdk: { available: true, resume_session_at_supported: true },
  cli: { available: false },
  rewind_available: true,
  preferred_transport: "sdk",
  warnings: [],
});
export const usage = {
  input_tokens: 5,
  cache_creation_input_tokens: 100,
  cache_read_input_tokens: 200,
  output_tokens: 2,
};
export const server = (id) => ({ harness: { env: { HARNESS_MCP_TOKEN: "test", HARNESS_MCP_CATALOG: id } } });

// What the real CLI sends when the connection drops behind a finished tool batch and a hook then stops it.
export const CUT = "API Error: Connection lost mid-response. The response above may be incomplete.";
export const cutNotice = (session_id) => ({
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
export const cutResult = (session_id) => ({
  type: "result",
  subtype: "success",
  session_id,
  is_error: true,
  stop_reason: "tool_use",
  terminal_reason: "hook_stopped",
  result: CUT,
  usage,
});

export const pixel = { type: "image", source: { type: "base64", media_type: "image/png", data: "aW1hZ2U=" } };
export async function exercise({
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
  const hostUrl = await listen(endpoint);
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
      ...(teamText === undefined ? {} : { team_updates_endpoint: hostUrl + "/team" }),
      ...(resumed ? { env: { CLAUDE_CONFIG_DIR: config } } : {}),
      ...(enabled
        ? {
            context_handoff: {
              endpoint: hostUrl,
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
