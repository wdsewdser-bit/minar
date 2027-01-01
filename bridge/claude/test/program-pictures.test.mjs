// Programs that become pictures between a batch of tool calls and the next request of the model.

import assert from "node:assert/strict";
import { appendFileSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { showPrograms } from "../program-pictures.mjs";
import { answer, call, jsonl, OTHER, runBatch, stopNote, transcript } from "./rewrite-fixture.mjs";
import { pixel, usage } from "./window-fixture.mjs";

const NOTE = "[shown as a picture at the top of the result]";
const label = { type: "text", text: "The program" };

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

test("a transcript that changes during every attempt stays as it is", async (t) => {
  const file = transcript(t, [call("one", "a()"), answer("one")]);
  let expected = readFileSync(file, "utf8");
  const beforeRename = () => {
    appendFileSync(file, "{}\n");
    expected += "{}\n";
  };
  await assert.rejects(showPrograms({ ...job(file, ["one"]), beforeRename }), /changed/);
  assert.equal(readFileSync(file, "utf8"), expected);
});

async function run(t, { draws = true, reply = true, ...turn } = {}) {
  const programs = reply ? [{ id: "one", blocks: [label, pixel] }] : [];
  const seen = await runBatch(t, {
    handoff: { draw_programs: draws },
    reply: ({ op }) => op === "draw_programs" && { programs, note: NOTE, rules: "Rules" },
    ...turn,
  });
  seen.drew = seen.ops.filter((op) => op.op === "draw_programs");
  seen.dropped = seen.ops.some((op) => op.op === "drop_programs");
  return seen;
}

test("program picture rewrite after handoff resumes the new native session with the new prefix", async (t) => {
  const systemPrompt = "Standing rules\n\nOLD_TOWER";
  const candidateSystemPrompt = "Standing rules";
  const seen = await runBatch(t, {
    afterHandoff: true,
    systemPrompt,
    handoff: { draw_programs: true, candidate_system_prompt: candidateSystemPrompt },
    reply: ({ op, native }) => {
      if (op === "prepare" && native === "old-native")
        return { switch: true, old: native, token: "switch", limit_tokens: 10000, prompt: "Fresh handoff" };
      if (op === "commit") return { committed: true };
      if (op === "draw_programs")
        return { programs: [{ id: "one", blocks: [label, pixel] }], note: NOTE, rules: "Rules" };
      return { switch: false };
    },
  });
  assert.deepEqual(
    seen.calls.map((call) => call.systemPrompt),
    [systemPrompt, candidateSystemPrompt, candidateSystemPrompt],
  );
  assert.equal(seen.calls[2].resume, "new-native");
  assert.equal(seen.toolRuns, 2);
  assert.ok(seen.text.includes(NOTE));
});

test("the turn stops at the batch and the same conversation goes on with the pictures", async (t) => {
  const seen = await run(t);
  assert.deepEqual(seen.drew[0].programs, [{ id: "one", code: "a()" }]);
  assert.equal(seen.calls.length, 2);
  assert.equal(seen.calls[1].resume, "old-native");
  assert.equal(seen.calls[1].resumeSessionAt, undefined);
  assert.equal(seen.prompts[0], "[harness] Go on.");
  assert.ok(seen.text.startsWith(OTHER + "\n"));
  assert.ok(seen.text.includes(NOTE) && seen.text.includes(pixel.source.data));
  assert.ok(!seen.text.includes("hook_stopped_continuation"), "the model does not hear of the stop");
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
  assert.equal(seen.text, jsonl([OTHER, call("one", "a()"), ...stopNote("u-one")]));
  assert.deepEqual(seen.warnings, ["PROGRAM_PICTURES_SKIPPED"]);
  assert.equal(seen.dropped, true);
});
