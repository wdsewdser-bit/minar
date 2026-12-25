// Where a session may rewind to: messages of its own transcript that leave no tool call open. The process may have been
// restarted since.

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";
import test from "node:test";
import { createBridgeServer } from "../main.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";
import { writeRewindFixture } from "./rewind-fixture.mjs";
import { OK_SELFCHECK } from "./strip-fixture.mjs";

const events = fs
  .readFileSync(new URL("../fixtures/sanitized/12-tt-t1-tool.jsonl", import.meta.url), "utf8")
  .split(/\r?\n/)
  .filter(Boolean)
  .map(JSON.parse);

function makeSession(calls) {
  return new ClaudeBridgeSession({
    selfCheckFn: async () => ({
      sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false },
      rewind_available: true,
      preferred_transport: "sdk",
      can_tail_strip_thinking: false,
      warnings: [],
    }),
    sdkQuery: ({ options }) => {
      calls.push(options);
      return (async function* () {
        for (const event of events) yield event;
      })();
    },
  });
}

test("intermediate_closed_anchor_survives_a_new_process_but_missing_and_open_anchors_are_rejected", async (t) => {
  const calls = [];
  const session = makeSession(calls);
  const rebuiltCalls = [];
  const rebuilt = makeSession(rebuiltCalls);
  try {
    await session.initialize();
    const seed = await session.sendTurn({ prompt: "seed" });
    const summary = await seed.completion;
    const transcript = writeRewindFixture(t, summary.session_id, events);
    const closed = summary.assistant_uuids.filter((u) => u.rewind_safe);
    const intermediate = closed.find((u) => u.uuid !== summary.safe_rewind_anchor);
    assert.ok(intermediate, "fixture must have a non-final closed checkpoint");
    const open = summary.assistant_uuids.find((u) => !u.tool_closed);
    assert.ok(open);
    await assert.rejects(
      () =>
        session.sendTurn({
          prompt: "unsafe",
          session_id: summary.session_id,
          resume_session_at: open.uuid,
          transcript_path: transcript,
        }),
      (e) => e.code === "UNSAFE_REWIND_ANCHOR",
    );
    assert.equal(calls.length, 1, "rejected rewind must not start an SDK query");
    const rewind = await session.sendTurn({
      prompt: "rewind intermediate",
      session_id: summary.session_id,
      resume_session_at: intermediate.uuid,
      transcript_path: transcript,
    });
    await rewind.completion;
    assert.equal(calls.at(-1).resumeSessionAt, intermediate.uuid);
    await rebuilt.initialize({ session_id: summary.session_id, transcript_path: transcript });
    await assert.rejects(
      () => rebuilt.sendTurn({ prompt: "missing", resume_session_at: "not-in-transcript" }),
      (e) => e.code === "UNSAFE_REWIND_ANCHOR",
    );
    assert.equal(rebuiltCalls.length, 0);
    await (await rebuilt.sendTurn({ prompt: "rewind after restart", resume_session_at: intermediate.uuid })).completion;
    assert.equal(rebuiltCalls.length, 1);
    assert.equal(rebuiltCalls[0].resume, summary.session_id);
    assert.equal(rebuiltCalls[0].resumeSessionAt, intermediate.uuid);
  } finally {
    await session.stop();
    await rebuilt.stop();
  }
});

test("assistant_without_uuid_does_not_fault_and_late_session_id_registers_all_closed_anchors", async (t) => {
  const calls = [];
  const session = new ClaudeBridgeSession({
    selfCheckFn: async () => ({
      sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false },
      rewind_available: true,
      preferred_transport: "sdk",
      warnings: [],
    }),
    sdkQuery: ({ options }) => {
      calls.push(options);
      return (async function* () {
        yield { type: "assistant", message: { content: [{ type: "text", text: "no uuid" }] } };
        yield { type: "assistant", uuid: "early", message: { content: [{ type: "text", text: "early" }] } };
        yield { type: "assistant", uuid: "final", message: { content: [{ type: "text", text: "final" }] } };
        yield { type: "result", session_id: "late-session", is_error: false, result: "done" };
      })();
    },
  });
  try {
    await session.initialize({ transcript_path: writeRewindFixture(t, "late-session", ["early", "final"]) });
    await (await session.sendTurn({ prompt: "seed" })).completion;
    await assert.rejects(
      () => session.sendTurn({ prompt: "bad", session_id: "late-session", resume_session_at: "unknown" }),
      (e) => e.code === "UNSAFE_REWIND_ANCHOR",
    );
    await (
      await session.sendTurn({ prompt: "early checkpoint", session_id: "late-session", resume_session_at: "early" })
    ).completion;
    assert.equal(calls.at(-1).resumeSessionAt, "early");
  } finally {
    await session.stop();
  }
});

test("split_fixture_thinking_is_stripped_and_all_public_anchors_remain_executable", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bridge-split-thinking-"));
  const file = path.join(dir, "transcript.jsonl");
  // The sanitized capture is stream-json rather than an on-disk transcript. Retain
  // its actual per-message layout/UUIDs, adding the user boundary and parent chain.
  const transcript = [{ type: "user", uuid: "initial-user", message: { role: "user", content: "run tool" } }];
  for (const event of events.filter((e) => e.type === "assistant" || e.type === "user")) {
    transcript.push({ ...event, parentUuid: transcript.at(-1).uuid });
  }
  fs.writeFileSync(file, transcript.map(JSON.stringify).join("\n") + "\n");
  const calls = [];
  const emitted = [];
  const session = new ClaudeBridgeSession({
    enableThinkingTailStrip: true,
    emitEvent: (event) => emitted.push(event),
    selfCheckFn: async () => ({
      sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false },
      rewind_available: true,
      preferred_transport: "sdk",
      can_tail_strip_thinking: true,
      warnings: [],
    }),
    sdkQuery: ({ options }) => {
      calls.push(options);
      return (async function* () {
        for (const event of events) yield event;
      })();
    },
  });
  try {
    await session.initialize({ transcript_path: file });
    const summary = await (await session.sendTurn({ prompt: "seed" })).completion;
    const anchors = summary.assistant_uuids.filter((u) => u.rewind_safe).map((u) => u.uuid);
    assert.deepEqual(anchors, ["a4c863c7-1574-4b0a-a7ee-38653a2dc1a6", "794f9bef-3486-4eed-be38-fc153b679671"]);
    const thinking = transcript.filter(
      (e) =>
        e.type === "assistant" &&
        e.message.content.every((c) => c.type === "thinking" || c.type === "redacted_thinking"),
    );
    assert.equal(thinking.length, 2, "fixture must retain both separate thinking entries");
    const result = await session.stripTail({ transcript_path: file });
    assert.equal(result.changed, true);
    assert.equal(result.strippedBlocks, 2);
    assert.equal(result.droppedEntries, 2);
    const remaining = fs.readFileSync(file, "utf8").trim().split(/\r?\n/).map(JSON.parse);
    assert.ok(!remaining.some((e) => thinking.some((t) => t.uuid === e.uuid)));
    for (const uuid of anchors) assert.ok(remaining.some((e) => e.uuid === uuid));
    assert.ok(emitted.some((e) => e.event === "tail_stripped" && e.data.strippedBlocks === 2));
    for (const { uuid } of thinking) {
      await assert.rejects(
        () =>
          session.sendTurn({
            prompt: "thinking is not a checkpoint",
            session_id: summary.session_id,
            resume_session_at: uuid,
          }),
        (e) => e.code === "UNSAFE_REWIND_ANCHOR",
      );
    }
    assert.equal(calls.length, 1, "unsafe thinking rewind must not start a query");
    for (const uuid of anchors) {
      await (
        await session.sendTurn({
          prompt: "rewind retained checkpoint",
          session_id: summary.session_id,
          resume_session_at: uuid,
        })
      ).completion;
      assert.equal(calls.at(-1).resumeSessionAt, uuid);
    }
  } finally {
    await session.stop();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("rewind_explicit_unknown_unsafe_and_cross_session_anchors_are_rejected", async (t) => {
  let calls = 0;
  const s = new ClaudeBridgeSession({
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () => {
      calls++;
      return (async function* () {
        yield { type: "system", session_id: "session-one" };
        yield {
          type: "assistant",
          uuid: calls === 1 ? "safe" : "new-safe",
          message: { content: [{ type: "text", text: "ok" }] },
        };
        yield { type: "assistant", uuid: "unsafe", message: { content: [{ type: "tool_use", id: "open" }] } };
        yield { type: "result", session_id: "session-one" };
      })();
    },
  });
  const transcript = writeRewindFixture(t, "session-one", [
    "safe",
    { type: "assistant", uuid: "unsafe", message: { content: [{ type: "tool_use", id: "open" }] } },
  ]);
  await s.initialize({ transcript_path: transcript });
  await (await s.sendTurn({ prompt: "seed" })).completion;
  for (const params of [
    { resume_session_at: "unsafe" },
    { resume_session_at: "unobserved" },
    { resume_session_at: "safe", session_id: "different-session", transcript_path: transcript },
  ]) {
    await assert.rejects(s.sendTurn({ prompt: "rewind", ...params }), { code: "UNSAFE_REWIND_ANCHOR" });
    assert.equal(s.state, SessionState.IDLE);
  }
  assert.equal(calls, 1);
  // A safe anchor from an earlier turn remains usable after another turn.
  const noise = await (await s.sendTurn({ prompt: "noise" })).completion;
  assert.equal(noise.safe_rewind_anchor, "new-safe");
  await assert.rejects(s.sendTurn({ prompt: "observed but not in the transcript", resume_session_at: "new-safe" }), {
    code: "UNSAFE_REWIND_ANCHOR",
  });
  assert.equal(calls, 2);
  await (await s.sendTurn({ prompt: "rewind", resume_session_at: "safe" })).completion;
  await s.stop();
});

test("protocol_rewind_without_safe_anchor_is_rejected_instead_of_starting_normal_turn", async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const frames = [];
  stdout.on("data", (chunk) => {
    for (const line of chunk.toString().trim().split("\n")) frames.push(JSON.parse(line));
  });
  let queries = 0;
  const server = createBridgeServer({
    stdin,
    stdout,
    stderr: new PassThrough(),
    sessionOptions: {
      selfCheckFn: OK_SELFCHECK,
      sdkQuery: () => {
        queries++;
        throw new Error("must not query");
      },
    },
  });
  try {
    await server.session.initialize();
    stdin.write(JSON.stringify({ id: "rewind-empty", op: "rewind", params: { prompt: "rewind" } }) + "\n");
    await server.waitForInFlight();
    const response = frames.find((frame) => frame.id === "rewind-empty");
    assert.equal(response.ok, false);
    assert.equal(response.error.code, "UNSAFE_REWIND_ANCHOR");
    assert.equal(queries, 0);
    await server.session.stop();
  } finally {
    server.cleanup();
  }
});

test("rewind_to_the_last_assistant_message_is_rejected_when_its_tool_is_open", async () => {
  const s = new ClaudeBridgeSession({
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", session_id: "only-tools" };
        yield { type: "assistant", uuid: "last-but-unsafe", message: { content: [{ type: "tool_use", id: "open" }] } };
        yield { type: "result", session_id: "only-tools" };
      })(),
  });
  await s.initialize();
  const summary = await (await s.sendTurn({ prompt: "seed" })).completion;
  assert.equal(summary.safe_rewind_anchor, null);
  assert.equal(summary.last_assistant_uuid, "last-but-unsafe");
  await assert.rejects(s.sendTurn({ prompt: "rewind", resume_session_at: summary.last_assistant_uuid }), {
    code: "UNSAFE_REWIND_ANCHOR",
  });
  await s.stop();
});
