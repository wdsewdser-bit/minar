import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import {
  click,
  findAll,
  labelled,
  type MountedNode,
  mountServer,
  mountWith,
  stubPage,
  type,
} from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { ModelPool } = await load("/src/features/settings/ModelPool.tsx");
const { createFieldDrafts } = await load("/src/lib/fieldDrafts.ts");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
const rows = (root: MountedNode) => findAll(root, (node) => String(node.props.class).startsWith("pool-item"));

/** The opened list. The server answers with fresh copies of its models; `window` is the saved limit of the first. */
async function openPool(t: TestContext) {
  stubPage(t);
  const server = { window: null as number | null, saved: [] as unknown[] };
  const [saving, setSaving] = createSignal(false);
  const fields = createFieldDrafts();
  const { root, dispose } = mountWith(nodes, ModelPool, {
    load: async () => ({
      items: ["alpha", "beta"].map((model_id) => ({
        provider_id: "x",
        model_id,
        enabled: true,
        context_window_override: model_id === "alpha" ? server.window : null,
      })),
    }),
    setEnabled: async () => {},
    setModelContextWindow: async (...args: unknown[]) => void server.saved.push(args),
    fields,
    bound: new Set(),
    keepalive: { load() {}, preview() {}, canSave: () => false },
    get saving() {
      return saving();
    },
  });
  t.after(dispose);
  await settle();
  click(labelled(root, "Manage available models"));
  return { root, server, fields, setSaving };
}

test("a search and a refresh keep the rows of the model pool", async (t) => {
  const { root, server, setSaving } = await openPool(t);
  const [alpha, beta] = rows(root);
  type(labelled(root, "Search models"), "alp");
  assert.equal(rows(root).length, 1);
  assert.ok(rows(root)[0] === alpha, "after a search");
  type(labelled(root, "Search models"), "");
  server.window = 64_000;
  setSaving(true);
  setSaving(false);
  await settle();
  assert.ok(rows(root)[0] === alpha, "after a refresh");
  assert.ok(beta.parent === null, "a row that did not match is made anew");
  assert.equal(labelled(root, "alpha Context limit").props.value, "64k");
});

test("a limit is saved for its model after a search has taken the row away", async (t) => {
  const { root, server, fields } = await openPool(t);
  const field = labelled(root, "alpha Context limit");
  field.props.onBlur({ currentTarget: { value: "32k" } });
  type(labelled(root, "Search models"), "beta");
  for (const change of fields.saveItems()) await change.run();
  assert.deepEqual(server.saved, [["x", "alpha", 32_000]]);
});
