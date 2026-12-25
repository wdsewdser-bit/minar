// A whole turn of the terminal channel, from the prompt to the end: its frames reach the host, and it ends.
import assert from "node:assert/strict";
import { tmpdir } from "node:os";
import test from "node:test";
import { INTERACTIVE } from "../channel.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

const MODEL = "claude-haiku-5-5";
const SESSION = "4b1f6f0a-58a7-4f0e-9c56-0d6f3a1f2c77";

/** The frames of a short answer, in the shape that interactive-query.mjs yields. */
async function* shortAnswer() {
  yield { type: "system", subtype: "init", session_id: SESSION, model: MODEL };
  yield {
    type: "assistant",
    session_id: SESSION,
    message: { id: "msg-1", role: "assistant", model: MODEL, content: [{ type: "text", text: "done" }] },
  };
  yield {
    type: "result",
    subtype: "success",
    is_error: false,
    session_id: SESSION,
    result: "done",
    usage: { input_tokens: 3, output_tokens: 1 },
  };
}

test("a turn of the terminal channel passes its frames on and ends", { timeout: 60_000 }, async () => {
  const events = [];
  const session = new ClaudeBridgeSession({
    channel: INTERACTIVE,
    interactiveQuery: () => ({ [Symbol.asyncIterator]: shortAnswer, close: async () => {} }),
    sdkQueryLoader: () => assert.fail("the terminal channel does not use the SDK"),
    selfCheckFn: async () => ({
      cli: { available: true, executable: "fake-claude.exe" },
      preferred_transport: "cli",
      warnings: [],
    }),
    emitEvent: (event) => events.push(event),
  });
  await session.initialize({ cwd: tmpdir(), model: MODEL });

  const turn = await session.sendTurn({ prompt: "hi" });
  const summary = await turn.completion;

  assert.equal(summary.is_error ?? false, false, JSON.stringify(summary));
  const frames = events.filter((event) => event.event === "stream_message").map((event) => event.data.type);
  assert.deepEqual(frames, ["system", "assistant", "result"]);
  assert.equal(session.state, "Idle");
  await session.stop();
});
