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
/** What the host says to a turn that goes on in a new window. */
export const CONTINUATION = "Continue, earlier action already completed";
/** The same for a turn that the host starts by itself. */
export const AUTO_CONTINUATION = "已换窗。只做账本中的 next_step，不要重做已完成的工作。";

const DEFAULTS = {
  // Why the turn may change its window. Without one of these the model asks for it with its first tool.
  enabled: true, // false: the host offers no new window
  automatic: false, // the host starts the turn after the end of the last one
  resumed: false, // a child goes on with an old conversation
  safety: false, // the provider refused the content of the old window
  // What the host answers.
  limit: 1000, // tokens that the first request of a new window may use
  declined: undefined, // its answer when it has to switch the window before the turn
  ledgerRejected: undefined,
  switchRejected: undefined,
  exhausted: false,
  rejectCommit: false,
  lostCommits: 0, // so many answers to "commit" never arrive
  commitBodyLimit: Infinity,
  pictures: undefined, // the overview of the work so far
  teamText: undefined, // the updates of the team that wait for the model
  resumeInputTokens: undefined,
  // What Claude does.
  failCandidate: false, // the first new window does not start
  retryHard: false, // the old window goes on and reaches the limit
  cutAtHandoff: false, // the connection drops where the old window stops
  earlyTool: false, // the new window wants to run a tool before its first message arrives
  // What the turn asks.
  inputPrompt: undefined,
  withImage: false,
  systemPrompt: "Prefix bytes\n\n固定",
};

/** The endpoint of the host. It keeps every request in `seen`. */
function hostEndpoint(options, seen) {
  return http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const raw = Buffer.concat(chunks);
    const args = JSON.parse(raw.toString("utf8"));
    const answer = (status, body) => {
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    };
    if (req.url === "/team") {
      assert.equal(req.headers["x-harness-mcp-token"], "test");
      seen.teamOps.push(args);
      if (args.op === "sent") seen.sentThrough = args.through;
      const waiting = ["offer", "offer_window"].includes(args.op) && !seen.sentThrough && options.teamText;
      return answer(200, waiting ? { through: 9, text: options.teamText } : {});
    }
    assert.equal(req.headers["x-harness-window-nonce"], "private");
    seen.ops.push(args);
    if (/^prepare(_auto|_resume|_safety)?$/.test(args.op)) return answer(200, windowPlan(options, seen, args));
    if (args.op !== "commit") return answer(200, { ok: true });
    if (raw.length > options.commitBodyLimit) {
      res.writeHead(413, { "Content-Type": "text/plain" });
      return res.end("Failed to buffer the request body: length limit exceeded");
    }
    if (options.rejectCommit) return answer(409, { error: "stale candidate" });
    if (seen.ops.filter((earlier) => earlier.op === "commit").length <= options.lostCommits)
      return req.socket.destroy();
    seen.committed = true;
    answer(200, { committed: true });
  });
}

function windowPlan(options, seen, { op, native }) {
  const { declined, ledgerRejected, switchRejected, exhausted } = options;
  if (declined && ["prepare_safety", "prepare_auto"].includes(op)) return declined;
  if (op === "prepare") {
    if (ledgerRejected) return { switch: false, ledger_rejected: ledgerRejected };
    if (switchRejected) return { switch: false, switch_rejected: switchRejected };
    if (exhausted) return { switch: false, budget_exhausted: true };
  }
  return {
    switch:
      op === "prepare_auto" || native === "old-native" || (options.secondCandidateFailure && native === "new-native"),
    token: options.secondCandidateFailure && native === "new-native" ? "proposal-2" : "proposal-1",
    old: options.secondCandidateFailure && native === "new-native" ? "new-native" : "old-native",
    limit_tokens: options.limit,
    forced: options.retryHard && seen.ops.some((earlier) => earlier.op === "failed"),
    prompt: options.automatic ? AUTO_CONTINUATION : CONTINUATION,
    pictures: options.pictures,
  };
}

const firstContent = async (prompt) => (await prompt[Symbol.asyncIterator]().next()).value.message.content;

/** Claude. The old window uses a tool and stops at its end; a new window answers. */
async function* scriptedClaude(options, seen, query) {
  const { automatic, continues, retryHard, teamText } = options;
  const index = seen.calls.push(query.options);
  const fresh = options.secondCandidateFailure
    ? index === 2 || index === 3
    : continues
      ? index === 1
      : automatic || index === 2 || index === 4;
  const session_id =
    options.secondCandidateFailure && index > 1
      ? index === 3
        ? "rejected-native"
        : "new-native"
      : fresh
        ? "new-native"
        : "old-native";
  if (fresh) await takeFirstPrompt(options, seen, query.prompt);
  else if (options.inputPrompt) seen.ordinaryPrompts.push(await firstContent(query.prompt));
  if (
    (options.failCandidate && (automatic || index === (continues ? 1 : 2))) ||
    (options.secondCandidateFailure && index === 3)
  )
    throw Error("candidate startup failed");

  yield { type: "system", subtype: "init", session_id };
  if (fresh && options.earlyTool) seen.earlyTool = askForTool(seen, query, session_id);
  const usesTool =
    !automatic &&
    !continues &&
    (index === 1 || (index === 3 && retryHard) || (options.secondCandidateFailure && index === 2));
  const message = {
    id: "model-" + index,
    model: "claude-haiku-5-5",
    usage: index === 3 && retryHard ? { ...usage, input_tokens: options.limit } : usage,
    content: usesTool
      ? [{ type: "tool_use", id: "old-tool-" + index, name: "mcp__harness__run_code", input: {} }]
      : [{ type: "text", text: "DONE" }],
  };
  yield { type: "stream_event", session_id, event: { type: "message_start", message } };
  yield { type: "assistant", session_id, uuid: "uuid-" + index, message };
  if (fresh && teamText !== undefined) await expectNoSecondOffer(options, seen, query, session_id);
  if (usesTool) {
    const stopped = yield* useTool(options, seen, query, { session_id, tool_use_id: "old-tool-" + index });
    if (stopped) return;
  } else if (fresh) {
    assert.equal(seen.committed, true, "candidate frames must be gated by a durable ACK");
  }
  yield { ...success(session_id), stop_reason: "end_turn", result: "DONE" };
}

const success = (session_id) => ({ type: "result", subtype: "success", session_id, is_error: false, usage });

async function takeFirstPrompt({ withImage, automatic, teamText }, seen, prompt) {
  const content = await firstContent(prompt);
  seen.candidatePrompts.push(content);
  if (teamText !== undefined) {
    assert.equal(seen.sentThrough, 0, "queueing the SDK prompt does not acknowledge delivery");
  } else if (withImage) {
    const text = automatic ? AUTO_CONTINUATION : CONTINUATION;
    assert.deepEqual(content, [{ type: "text", text }, pixel]);
  }
}

/** The answer of the hook that every tool has to pass, and whether the host had activated the window by then. */
const askForTool = (seen, { options }, session_id) =>
  options.hooks.PreToolUse[0].hooks[0]({ session_id }).then((answer) => ({ answer, activated: seen.committed }));

/** The new window has the updates in its first prompt. They are confirmed, and its first batch does not repeat them. */
async function expectNoSecondOffer({ teamText }, seen, { options }, session_id) {
  assert.equal(seen.sentThrough, teamText ? 9 : 0);
  const batch = { session_id, tool_calls: [{ tool_use_id: "synthetic-tool" }] };
  assert.deepEqual(await options.hooks.PostToolBatch[0].hooks[0](batch), {});
}

/** One batch with one tool. Returns whether the host stopped Claude behind it. */
async function* useTool(options, seen, { options: { hooks } }, { session_id, tool_use_id }) {
  if (options.enabled) await hooks.PreToolUse[0].hooks[0]({ session_id });
  seen.toolRuns++;
  const content = [{ type: "tool_result", tool_use_id, content: "action complete" }];
  yield { type: "user", session_id, message: { content } };
  const decision = await hooks.PostToolBatch[0].hooks[0]({ session_id });
  const additionalContext = options.ledgerRejected || options.switchRejected;
  if (additionalContext) {
    assert.deepEqual(decision, { hookSpecificOutput: { hookEventName: "PostToolBatch", additionalContext } });
    return false;
  }
  if (!options.enabled) return false;
  assert.equal(decision.continue, false);
  if (options.cutAtHandoff) {
    yield cutNotice(session_id);
    yield cutResult(session_id);
    throw Error("Claude Code returned an error result: " + CUT);
  }
  yield { ...success(session_id), stop_reason: "tool_use" };
  return true;
}

/** The transcript of the old window. Its last usage is not near the end, and a line of a child is behind it. */
function writeOldTranscript(config) {
  const project = join(config, "projects", config.replace(/[^a-zA-Z0-9]/g, "-"));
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

const turnRequest = (options, hostUrl, config) => ({
  turn_id: "one-run",
  prompt:
    options.inputPrompt ?? (options.withImage ? [{ type: "text", text: "Initial request" }, pixel] : "Initial request"),
  system_prompt: options.systemPrompt,
  poll_quota: false,
  mcp_servers: server("base"),
  ...(options.teamText === undefined ? {} : { team_updates_endpoint: hostUrl + "/team" }),
  ...(options.continues ? { env: { CLAUDE_CONFIG_DIR: config } } : {}),
  ...(options.enabled
    ? {
        context_handoff: {
          endpoint: hostUrl,
          nonce: "private",
          catalog_id: "sdk",
          after_turn: options.automatic,
          on_resume: options.resumed,
          safety_switch: options.safety,
          resume_input_tokens: options.resumeInputTokens,
          candidate_system_prompt: options.candidateSystemPrompt,
        },
      }
    : {}),
});

const withDefaults = (changes) => {
  const options = { ...DEFAULTS, ...changes };
  return { ...options, continues: options.resumed || options.safety };
};

/** What Claude, the host and the user got, and the summary or the error of the turn. */
async function runTurn(options) {
  const seen = {
    calls: [],
    ops: [],
    events: [],
    teamOps: [],
    candidatePrompts: [],
    ordinaryPrompts: [],
    earlyTool: null,
    sentThrough: 0,
    toolRuns: 0,
    committed: false,
  };
  const endpoint = hostEndpoint(options, seen);
  const hostUrl = await listen(endpoint);
  const sizeKnown = options.resumeInputTokens !== undefined;
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 1,
    emitEvent: (event) => seen.events.push(event),
    transcriptResolver: sizeKnown ? () => assert.fail("host usage must bypass transcript resolution") : undefined,
    sdkQuery: (query) => scriptedClaude(options, seen, query),
  });
  const config = mkdtempSync(join(tmpdir(), "resume-config-"));
  if (options.resumed && !options.safety && !sizeKnown) writeOldTranscript(config);
  try {
    await bridge.initialize({
      model: "claude-haiku-5-5",
      cwd: config,
      ...(options.automatic || options.continues ? { session_id: "old-native" } : {}),
    });
    const turn = await bridge.sendTurn(turnRequest(options, hostUrl, config));
    const end = await turn.completion.then(
      (summary) => ({ summary }),
      (error) => ({ error }),
    );
    return { ...seen, ...end };
  } finally {
    await bridge.stop();
    rmSync(config, { recursive: true, force: true });
    endpoint.closeAllConnections();
    await new Promise((resolve) => endpoint.close(resolve));
  }
}

/** Runs a turn to its end. For the user it is one turn, no matter how many windows it had. */
export async function exercise(changes) {
  const options = withDefaults(changes);
  const run = await runTurn(options);
  assert.ifError(run.error);
  const count = (matches) => run.events.filter(matches).length;
  assert.equal(run.summary.turn_id, "one-run");
  if (!options.exhausted) assert.equal(run.summary.result_text, "DONE");
  assert.equal(
    count((e) => e.event === "turn_started"),
    1,
  );
  assert.equal(
    count((e) => e.event === "turn_completed"),
    1,
  );
  assert.equal(
    count((e) => e.event === "stream_message" && e.data.type === "result"),
    1,
  );
  assert.equal(
    run.toolRuns,
    options.automatic || options.continues ? 0 : options.retryHard || options.secondCandidateFailure ? 2 : 1,
  );
  return run;
}

/** Runs a turn that must fail. */
export async function failedTurn(changes) {
  const run = await runTurn(withDefaults(changes));
  assert.ok(run.error, "the turn must fail");
  return run;
}
