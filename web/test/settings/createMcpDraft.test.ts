import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { mountServer } from "../helpers/mountNodes.ts";

const { load } = await mountServer();
const { createRoot } = await load("solid-js");
const { createMcpDraft } = await load("/src/features/settings/drafts/createMcpDraft.ts");

const tools = {
  enabled: true,
  command: "node",
  args: ["server.mjs"],
  env: {},
  timeout_secs: 120,
  allowed_tools: [],
  blocked_tools: [],
};
const runtime = { servers: [], tools: [], catalog_fingerprint: "" };

/** A draft of the settings with one server. `saved` holds what the server was asked to save. */
async function openDraft(t: TestContext) {
  const saved: any[] = [];
  const mcp = createRoot((dispose: () => void) => {
    t.after(dispose);
    return createMcpDraft({
      loadMcp: async () => ({ config: { servers: { tools } }, runtime }),
      saveMcp: async (config: object) => {
        saved.push(config);
        return { config, runtime };
      },
    });
  });
  await mcp.refresh();
  const save = async () => {
    for (const item of mcp.saveItems()) await item.run();
  };
  return { mcp, saved, save };
}

test("a change of a server is a draft until it is saved, and can be taken back", async (t) => {
  const { mcp, saved, save } = await openDraft(t);
  assert.deepEqual([mcp.dirtyLabels(), mcp.saveItems()], [[], []]);
  mcp.enable("tools", false);
  assert.deepEqual(mcp.dirtyLabels(), ["MCP servers"]);
  assert.equal(mcp.state().config.servers.tools.enabled, true, "the saved state stays");
  mcp.discard();
  assert.equal(mcp.dirty(), false);
  mcp.edit("tools", { command: "npx" });
  await save();
  assert.deepEqual(saved, [{ servers: { tools: { ...tools, command: "npx" } } }]);
  assert.equal(mcp.dirty(), false);
});

test("arguments that cannot be read stay as typed and are not saved", async (t) => {
  const { mcp, saved, save } = await openDraft(t);
  mcp.editText("tools", "args", '["server.mjs", ');
  assert.equal(mcp.typed().tools.args, '["server.mjs", ');
  assert.ok(mcp.error());
  await assert.rejects(save(), /The arguments of tools are not valid: /);
  mcp.editText("tools", "args", '["server.mjs", "--all"]');
  assert.equal(mcp.error(), "");
  await save();
  assert.deepEqual(
    saved.map(({ servers }) => servers.tools.args),
    [["server.mjs", "--all"]],
  );
});

test("a server that is still being filled in stops the save until it is added", async (t) => {
  const { mcp, saved, save } = await openDraft(t);
  mcp.editNewServer({ name: "more" });
  assert.equal(mcp.dirty(), true);
  await assert.rejects(save(), /Add the MCP server you are filling in first, or clear the form/);
  mcp.addServer();
  assert.equal(mcp.error(), "The start command is missing");
  mcp.editNewServer({ command: "npx" });
  mcp.addServer();
  assert.deepEqual([mcp.error(), mcp.newServer().name], ["", ""]);
  await save();
  assert.deepEqual(Object.keys(saved[0].servers), ["tools", "more"]);
});

test("eager MCP compatibility is opt-in and preserved when editing server drafts", async (t) => {
  const { mcp, saved, save } = await openDraft(t);
  assert.equal(mcp.draft().eager_tool_definitions ?? false, false);
  mcp.eagerToolDefinitions(true);
  mcp.edit("tools", { command: "npx" });
  await save();
  assert.equal(saved[0].eager_tool_definitions, true);
  mcp.eagerToolDefinitions(false);
  await save();
  assert.equal(saved[1].eager_tool_definitions, undefined);
});
