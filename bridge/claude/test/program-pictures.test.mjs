// Programs that become pictures between a batch of tool calls and the next request of the model.

import assert from "node:assert/strict";
import { appendFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { listen } from "../../test/listen.mjs";
import { showPrograms } from "../program-pictures.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { pixel, selfCheckFn, server, usage } from "./window-fixture.mjs";

const NOTE = "[shown as a picture at the top of the result]";
const RUN = "mcp__harness__run_code";
const label = { type: "text", text: "The program" };
const call = (id, code) => ({
  type: "assistant",
  uuid: "a-" + id,
  message: { content: [{ type: "tool_use", id, name: RUN, input: { code } }] },
});
const answer = (id, extra = {}) => ({
  type: "user",
  uuid: "u-" + id,
  message: { content: [{ type: "tool_result", tool_use_id: id, content: "printed", ...extra }] },
  toolUseResult: "printed",
});
// Spaces that JSON.stringify would not write show that a line kept its bytes.
const OTHER = '{ "type": "user", "uuid": "first",  "message": {"content": "Go. one"} }';
const jsonl = (rows) => rows.map((row) => (typeof row === "string" ? row : JSON.stringify(row))).join("\n") + "\n";

const transcript = (t, rows) => {
  const dir = mkdtempSync(join(tmpdir(), "program-pictures-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const file = join(dir, "old-native.jsonl");
  writeFileSync(file, jsonl(rows));
  return file;
};

const job = (file, ids) => ({
  file,
  ids,
  programs: new Map(ids.map((id) => [id, [label, pixel]])),
  note: NOTE,
  rules: "Rules",
  timeoutMs: 50,
});

test("only the calls that succeeded change, and every other line keeps its bytes", async (t) => {
  const rows = [OTHER, call("bad", "throw 1"), answer("bad", { is_error: true }), call("one", "a()"), answer("one")];
  const file = transcript(t, rows);
  assert.equal(await showPrograms(job(file, ["bad", "one"])), 1);
  const lines = readFileSync(file, "utf8").split("\n");
  assert.deepEqual(lines.slice(0, 3), jsonl(rows).split("\n").slice(0, 3));
  const [written, result] = [JSON.parse(lines[3]), JSON.parse(lines[4])];
  assert.equal(written.uuid, "a-one");
  assert.equal(written.message.content[0].input.code, NOTE);
  assert.deepEqual(result.message.content[0].content, [
    { type: "text", text: "Rules" },
    label,
    pixel,
    { type: "text", text: "printed" },
  ]);
  assert.equal("toolUseResult" in result, false);
  assert.equal(lines.at(-1), "");
});

test("a transcript that changes during the rewrite stays as it is", async (t) => {
  const file = transcript(t, [call("one", "a()"), answer("one")]);
  const before = readFileSync(file, "utf8");
  const beforeRename = () => appendFileSync(file, "{}\n");
  await assert.rejects(showPrograms({ ...job(file, ["one"]), beforeRename }), /changed/);
  assert.equal(readFileSync(file, "utf8"), before + "{}\n");
});

/** One turn: a batch with a program, then what the host and a scripted Claude do with it. */
async function run(t, { draws = true, reply = true, recorded = true, steer = false } = {}) {
  const seen = { calls: [], ops: [], events: [], prompts: [], toolRuns: 0 };
  const file = transcript(t, [OTHER]);
  const host = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const args = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    seen.ops.push(args);
    const programs = reply ? [{ id: "one", blocks: [label, pixel] }] : [];
    const body = args.op === "draw_programs" ? { programs, note: NOTE, rules: "Rules" } : { switch: false };
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify(body));
  });
  const url = await listen(host);
  t.after(() => new Promise((resolve) => host.close(resolve)));
  let bridge;
  async function* claude(query) {
    const index = seen.calls.push(query.options);
    const session_id = "old-native";
    if (index > 1) {
      seen.prompts.push((await query.prompt[Symbol.asyncIterator]().next()).value.message.content);
    }
    const message = { id: "model-" + index, model: "claude-haiku-5-5", usage, content: [] };
    yield { type: "system", subtype: "init", session_id };
    yield { type: "stream_event", session_id, event: { type: "message_start", message } };
    const done = { type: "result", subtype: "success", session_id, is_error: false, usage, result: "DONE" };
    if (index === 1) {
      message.content = [{ type: "tool_use", id: "one", name: RUN, input: { code: "a()" } }];
      yield { type: "assistant", session_id, uuid: "a-one", message };
      seen.toolRuns++;
      appendFileSync(file, jsonl(recorded ? [call("one", "a()"), answer("one")] : [call("one", "a()")]));
      yield { type: "user", session_id, message: { content: answer("one").message.content } };
      if (steer) await bridge.steer("wait");
      const decision = await query.options.hooks.PostToolBatch[0].hooks[0]({
        session_id,
        transcript_path: file,
        tool_calls: [{ tool_use_id: "one", tool_name: RUN, tool_input: { code: "a()" } }],
      });
      if (decision.continue === false) return yield { ...done, stop_reason: "tool_use" };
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
    poll_quota: false,
    mcp_servers: server("base"),
    context_handoff: { endpoint: url, nonce: "private", catalog_id: "sdk", draw_programs: draws },
  });
  seen.summary = await turn.completion;
  seen.text = readFileSync(file, "utf8");
  seen.drew = seen.ops.filter((op) => op.op === "draw_programs");
  seen.dropped = seen.ops.some((op) => op.op === "drop_programs");
  const events = (match) => seen.events.filter(match);
  seen.results = events((e) => e.event === "stream_message" && e.data.type === "result");
  seen.warnings = events((e) => e.event === "warning" && e.data.code === "PROGRAM_PICTURES_SKIPPED");
  seen.usages = events((e) => e.event === "window_usage");
  assert.equal(seen.toolRuns, 1);
  assert.equal(seen.results.length, 1);
  assert.equal(events((e) => e.event === "window_handoff").length, 0);
  return seen;
}

test("the turn stops at the batch and the same conversation goes on with the pictures", async (t) => {
  const seen = await run(t);
  assert.deepEqual(seen.drew[0].programs, [{ id: "one", code: "a()" }]);
  assert.equal(seen.calls.length, 2);
  assert.equal(seen.calls[1].resume, "old-native");
  assert.equal(seen.calls[1].resumeSessionAt, undefined);
  assert.equal(seen.prompts[0], "[harness] Go on.");
  assert.ok(seen.text.startsWith(OTHER + "\n"));
  assert.ok(seen.text.includes(NOTE) && seen.text.includes(pixel.source.data));
  assert.equal(seen.usages.length, 1);
  assert.equal(seen.results[0].data.usage.input_tokens, 2 * usage.input_tokens);
  assert.equal(seen.dropped, false);
});

test("without the option the bridge asks for no pictures", async (t) => {
  const seen = await run(t, { draws: false });
  assert.equal(seen.drew.length, 0);
  assert.equal(seen.calls.length, 1);
});

test("a batch with nothing to draw goes on", async (t) => {
  const seen = await run(t, { reply: false });
  assert.equal(seen.drew.length, 1);
  assert.equal(seen.calls.length, 1);
});

test("a message that the model has not read keeps the turn running", async (t) => {
  const seen = await run(t, { steer: true });
  assert.equal(seen.drew.length, 0);
  assert.equal(seen.calls.length, 1);
});

test("a transcript that cannot be rewritten goes on unchanged", async (t) => {
  const seen = await run(t, { recorded: false });
  assert.equal(seen.calls.length, 2);
  assert.equal(seen.text, jsonl([OTHER, call("one", "a()")]));
  assert.equal(seen.warnings.length, 1);
  assert.equal(seen.dropped, true);
});
