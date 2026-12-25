import assert from "node:assert/strict";
import { test } from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";

const NATIVE_ID = "native";
const selfCheckFn = async () => ({
  sdk: { available: true, resume_session_at_supported: true },
  cli: { available: false },
  rewind_available: true,
  preferred_transport: "sdk",
  warnings: [],
});

const event = (type, rest) => ({ type: "stream_event", session_id: NATIVE_ID, event: { type, index: 0, ...rest } });
const piece = (type, rest) => event("content_block_delta", { delta: { type, ...rest } });

/** The messages that the host gets of a turn in which Claude writes these ones. */
async function messagesForHost(messages) {
  const sent = [];
  const session = new ClaudeBridgeSession({
    selfCheckFn,
    emitEvent: (frame) => frame.event === "stream_message" && sent.push(frame.data),
    sdkQuery: async function* () {
      yield { type: "system", subtype: "init", session_id: NATIVE_ID };
      yield* messages;
      yield { type: "result", subtype: "success", session_id: NATIVE_ID, is_error: false, result: "done" };
    },
  });
  await session.initialize();
  try {
    await (await session.sendTurn({ prompt: "go" })).completion;
  } finally {
    await session.stop();
  }
  assert.deepEqual([sent[0].type, sent.at(-1).type], ["system", "result"]);
  return sent.slice(1, -1);
}

test("the host gets the pieces of a message that it reads, and no others", async () => {
  const sent = await messagesForHost([
    event("message_start", { message: { id: "m1", usage: { input_tokens: 5 } } }),
    event("ping"),
    event("content_block_start", { content_block: { type: "thinking", thinking: "" } }),
    piece("thinking_delta", { thinking: "Hm" }),
    piece("thinking_delta", { thinking: "", estimated_tokens: 50 }),
    piece("signature_delta", { signature: "c2ln" }),
    event("content_block_stop"),
    piece("text_delta", { text: "Hi" }),
    piece("input_json_delta", { partial_json: '{"path":' }),
    piece("input_json_delta", { partial_json: '"a.txt"}' }),
    event("message_delta", { usage: { output_tokens: 9 } }),
    event("message_stop"),
  ]);
  assert.deepEqual(
    sent.map(({ event }) => event.delta?.type ?? event.type),
    ["message_start", "thinking_delta", "thinking_delta", "text_delta", "message_delta", "message_stop"],
  );
});

test("a long tool input still shows the host that Claude is at work", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1_000_000 });
  const input = piece("input_json_delta", { partial_json: "x" });
  async function* minuteOfInput() {
    for (let second = 0; second < 60; second++) {
      yield input;
      t.mock.timers.tick(1000);
    }
  }
  // The server ends a turn from which nothing comes for a time.
  assert.equal((await messagesForHost(minuteOfInput())).length, 5);
});

test("background_tasks_changed_guards_non_array_tasks", async () => {
  const session = new ClaudeBridgeSession({
    selfCheckFn,
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "s-bg" };
        yield { type: "system", subtype: "background_tasks_changed", session_id: "s-bg", tasks: null };
        yield { type: "system", subtype: "background_tasks_changed", session_id: "s-bg", tasks: "bad" };
        yield { type: "result", session_id: "s-bg", is_error: false, result: "ok" };
      })(),
  });
  try {
    await session.initialize();
    const sum = await (await session.sendTurn({ prompt: "hi", poll_quota: false })).completion;
    assert.equal(sum.result_text, "ok");
  } finally {
    await session.stop();
  }
});
