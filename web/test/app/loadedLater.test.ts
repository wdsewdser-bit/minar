import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { test } from "node:test";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { vite, load, nodes } = await mountServer();

test("the first download leaves out what is opened later", async () => {
  const eager = new Set<string>();
  const visit = async (url: string) => {
    if (eager.has(url)) return;
    eager.add(url);
    const { deps } = (await vite.transformRequest(url, { ssr: true }))!;
    for (const dep of deps!) if (dep.startsWith("/src/")) await visit(dep);
  };
  await visit("/src/app/App.tsx");
  assert.ok(
    eager.has("/src/features/sessions/SessionPanel.tsx") && eager.has("/src/features/timeline/projection.ts"),
    "the walk follows static imports",
  );
  const later = [
    "app/InspectorContent.tsx",
    "features/automations/AutomationList.tsx",
    "features/ledger/LedgerPanel.tsx",
    "features/runs/RunReceiptDialog.tsx",
    "features/settings/Settings.tsx",
    "features/subagents/SubagentList.tsx",
  ].map((file) => `/src/${file}`);
  for (const url of later) assert.ok(existsSync(new URL(`../..${url}`, import.meta.url)), `${url} is a file`);
  assert.deepEqual(
    later.filter((url) => eager.has(url)),
    [],
  );
});

test("a page that loads on first use says so, explains a failure, retries, and opens at once afterwards", async () => {
  const { LazyPage, createLazyPage } = await load("/src/components/LazyPage.tsx");
  const fetches: Array<{ arrive: (module: { body: string }) => void; fail: (reason: Error) => void }> = [];
  const page = createLazyPage(
    () =>
      new Promise((arrive, fail) => {
        fetches.push({ arrive, fail });
      }),
  );
  const open = () =>
    mountWith(nodes, LazyPage, { name: "Settings", page, children: (module: { body: string }) => module.body });
  const settle = () => new Promise((resolve) => setImmediate(resolve));

  const left = open();
  assert.equal(textOf(left.root), "Loading Settings…");
  left.dispose();
  const { root, dispose } = open();
  assert.equal(fetches.length, 1, "coming back while it is on its way does not fetch it twice");
  fetches[0].fail(new Error("Failed to fetch dynamically imported module"));
  await settle();
  const button = (label: string) => findAll(root, (node) => node.tag === "button" && textOf(node) === label)[0];
  assert.match(textOf(root), /^Settings did not load.*Failed to fetch dynamically imported module/);
  assert.ok(button("Reload this page"), "after a release the old file is gone and only a reload helps");
  button("Try again").props.onClick();
  assert.equal(textOf(root), "Loading Settings…");
  fetches[1].arrive({ body: "设置内容" });
  await settle();
  assert.equal(textOf(root), "设置内容");
  dispose();

  const again = open();
  assert.equal(textOf(again.root), "设置内容", "no flash of the loading hint");
  assert.equal(fetches.length, 2);
  again.dispose();
});
