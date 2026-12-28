import assert from "node:assert/strict";
import test from "node:test";
import { createSdkMcpServer, tool } from "@anthropic-ai/claude-agent-sdk";
import { HANG_MS } from "../../test/child.mjs";
import { PLAIN_IMAGES } from "../tool-images.mjs";
import { ask, startApi } from "./sdk-fixture.mjs";

const PIXEL = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/** What the model gets from a tool that returns text, a picture and text, and the settings of the query. */
async function toolResult(t, hooks) {
  const requests = [];
  const api = await startApi(t, (body) => {
    requests.push(body);
    return requests.length === 1 ? { tool: "mcp__harness__draw" } : undefined;
  });
  const content = [
    { type: "text", text: "before" },
    { type: "image", data: PIXEL, mimeType: "image/png" },
    { type: "text", text: "after" },
  ];
  const draw = tool("draw", "Draws", {}, async () => ({ content }), { alwaysLoad: true });
  const harness = createSdkMcpServer({ name: "harness", version: "1.0.0", tools: [draw] });
  // Only a session that is kept on the disk keeps the images there.
  await ask(t, api, { mcpServers: { harness }, allowedTools: ["mcp__harness__*"], hooks, persistSession: true });
  const blocks = requests[1].messages.flatMap((message) => (Array.isArray(message.content) ? message.content : []));
  return blocks.find(({ type }) => type === "tool_result").content;
}

test("the model gets the images of the tools without the path of a copy", { timeout: HANG_MS }, async (t) => {
  const [plain, asIs] = await Promise.all([toolResult(t, { PostToolUse: [PLAIN_IMAGES] }), toolResult(t)]);
  assert.deepEqual(
    plain.map(({ type, text }) => text ?? type),
    ["before", "image", "after"],
  );
  assert.equal(plain[1].source.media_type, "image/png");
  assert.match(asIs[2].text, /^\[Image: source: /, "Claude Code still adds the line that the hook is for");
});

test("a result without images stays as it is", async () => {
  const [hook] = PLAIN_IMAGES.hooks;
  assert.deepEqual(await hook({ tool_response: [{ type: "text", text: "see [Image: source: a.png]" }] }), {});
  assert.deepEqual(await hook({ tool_response: "text" }), {});
});
