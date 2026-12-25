import assert from "node:assert/strict";
import { test } from "node:test";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createRoot } = await load("solid-js");
const { createMcpDraft } = await load("/src/features/settings/drafts/createMcpDraft.ts");
const { McpCard } = await load("/src/features/settings/cards/McpCard.tsx");

const runtime = { servers: [], tools: [], catalog_fingerprint: "0123456789abcdef0123" };

test("stored servers that cannot be read are reported until new ones are saved", async (t) => {
  const mcp = createRoot(() =>
    createMcpDraft({
      loadMcp: async () => ({ config: { servers: {} }, runtime, config_error: "missing field `command`" }),
      saveMcp: async (config: object) => ({ config, runtime }),
    }),
  );
  const { root, dispose } = mountWith(nodes, McpCard, { mcp, saving: false });
  t.after(dispose);
  const alerts = () => findAll(root, (node) => node.props.role === "alert").map((node) => textOf(node));
  await mcp.refresh();
  assert.match(
    alerts().join("|"),
    /The saved MCP settings cannot be read, so no MCP server was started \(missing field `command`\)\. When you save new ones, the old content is kept in the database/,
  );
  mcp.editNewServer({ name: "docs", command: "docs" });
  mcp.addServer();
  await mcp.saveItems()[0].run();
  assert.deepEqual(alerts(), []);
});
