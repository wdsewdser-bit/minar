// A turn whose transcript is rewritten behind a batch of tool calls: the file, a scripted Claude and a scripted host.

import assert from "node:assert/strict";
import { appendFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { listen } from "../../test/listen.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { selfCheckFn, server, usage } from "./window-fixture.mjs";

export const RUN = "mcp__harness__run_code";
export const call = (id, code) => ({
  type: "assistant",
  uuid: "a-" + id,
  message: { content: [{ type: "tool_use", id, name: RUN, input: { code } }] },
});
export const answer = (id, extra = {}) => ({
  type: "user",
  uuid: "u-" + id,
  message: { content: [{ type: "tool_result", tool_use_id: id, content: "printed", ...extra }] },
  toolUseResult: "printed",
});
/** What the CLI writes when a hook stops it behind the row `last`. The model would read the first line. */
export const stopNote = (last) => [
  { type: "attachment", uuid: "note", parentUuid: last, attachment: { type: "hook_stopped_continuation" } },
  { type: "last-prompt", leafUuid: "note" },
];
// Spaces that JSON.stringify would not write show that a line kept its bytes.
export const OTHER = '{ "type": "user", "uuid": "first",  "message": {"content": "Go. one"} }';
export const jsonl = (rows) =>
  rows.map((row) => (typeof row === "string" ? row : JSON.stringify(row))).join("\n") + "\n";

export const transcript = (t, rows) => {
  const dir = mkdtempSync(join(tmpdir(), "rewrite-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const file = join(dir, "old-native.jsonl");
  writeFileSync(file, jsonl(rows));
  return file;
};

/**
 * One turn with one batch, the call "one". `reply` is what the host answers, `rows` what the transcript has before, and
 * `said` the lines of the answer. It took `thinking` tokens of thought.
 */
export async function runBatch(t, options) {
  const { handoff = {}, reply, rows = [OTHER], recorded = true, steer = false, afterHandoff = false } = options;
  const { said = [call("one", "a()")], input = { code: "a()" }, thinking = 0 } = options;
  const seen = { calls: [], ops: [], events: [], prompts: [], toolRuns: 0 };
  const file = transcript(t, rows);
  const host = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const args = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    seen.ops.push(args);
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify(reply?.(args) || { switch: false }));
  });
  const url = await listen(host);
  t.after(() => new Promise((resolve) => host.close(resolve)));
  let bridge;
  async function* claude(query) {
    const index = seen.calls.push(query.options);
    const session_id = afterHandoff && index > 1 ? "new-native" : "old-native";
    if (index > 1) {
      seen.prompts.push((await query.prompt[Symbol.asyncIterator]().next()).value.message.content);
    }
    const message = { id: "model-" + index, model: "claude-haiku-5-5", usage, content: [] };
    yield { type: "system", subtype: "init", session_id };
    yield { type: "stream_event", session_id, event: { type: "message_start", message } };
    const done = { type: "result", subtype: "success", session_id, is_error: false, usage, result: "DONE" };
    if (afterHandoff && index === 1) {
      message.content = [{ type: "tool_use", id: "handoff-tool", name: RUN, input: {} }];
      yield { type: "assistant", session_id, uuid: "a-handoff", message };
      yield {
        type: "user",
        session_id,
        message: { content: [{ type: "tool_result", tool_use_id: "handoff-tool", content: "action complete" }] },
      };
      seen.toolRuns++;
      assert.equal((await query.options.hooks.PostToolBatch[0].hooks[0]({ session_id })).continue, false);
      return yield { ...done, stop_reason: "tool_use" };
    }
    if (index === (afterHandoff ? 2 : 1)) {
      message.content = [{ type: "tool_use", id: "one", name: RUN, input }];
      yield { type: "assistant", session_id, uuid: "a-one", message };
      const spent = { output_tokens: thinking + 9, output_tokens_details: { thinking_tokens: thinking } };
      yield { type: "stream_event", session_id, event: { type: "message_delta", delta: {}, usage: spent } };
      seen.toolRuns++;
      appendFileSync(file, jsonl(recorded ? [...said, answer("one")] : said));
      yield { type: "user", session_id, message: { content: answer("one").message.content } };
      if (steer) await bridge.steer("wait");
      const decision = await query.options.hooks.PostToolBatch[0].hooks[0]({
        session_id,
        transcript_path: file,
        tool_calls: [{ tool_use_id: "one", tool_name: RUN, tool_input: input }],
      });
      if (decision.continue === false) {
        appendFileSync(file, jsonl(stopNote("u-one")));
        return yield { ...done, stop_reason: "tool_use" };
      }
    }
    yield { ...done, stop_reason: "end_turn" };
  }
  bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 50,
    emitEvent: (event) => seen.events.push(event),
    sdkQuery: claude,
  });
  t.after(() => bridge.stop());
  await bridge.initialize({ model: "claude-haiku-5-5", cwd: tmpdir() });
  const turn = await bridge.sendTurn({
    turn_id: "one-run",
    prompt: "Initial request",
    system_prompt: options.systemPrompt,
    poll_quota: false,
    mcp_servers: server("base"),
    context_handoff: { endpoint: url, nonce: "private", catalog_id: "sdk", ...handoff },
  });
  seen.summary = await turn.completion;
  seen.text = readFileSync(file, "utf8");
  const events = (match) => seen.events.filter(match);
  seen.results = events((e) => e.event === "stream_message" && e.data.type === "result");
  seen.warnings = events((e) => e.event === "warning").map((e) => e.data.code);
  seen.usages = events((e) => e.event === "window_usage");
  assert.equal(seen.toolRuns, afterHandoff ? 2 : 1);
  assert.equal(seen.results.length, 1);
  assert.equal(events((e) => e.event === "window_handoff").length, afterHandoff ? 1 : 0);
  return seen;
}
