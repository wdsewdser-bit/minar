import assert from "node:assert/strict";
import { test } from "node:test";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();

const { DiffTab } = await load("/src/features/inspector/DiffTab.tsx");

test("the badge counts real checkpoints, and only when the server supports them", () => {
  const session = (checkpoints: string[]) => ({ session_id: "s1", ledgerNotes: [], messages: [], checkpoints });
  const badge = (props: object) => {
    const { root, dispose } = mountWith(nodes, DiffTab, {
      files: [],
      onSelect: () => {},
      revertPreviewAvailable: true,
      ...props,
    });
    const card = findAll(root, (node) => node.props.class === "panel-card" && textOf(node).startsWith("Go back"))[0];
    const found = findAll(card, (node) => String(node.props.class).startsWith("micro-badge"))[0];
    dispose();
    return [textOf(found), String(found.props.class).includes("ok")];
  };
  assert.deepEqual(badge({ session: session(["cp-1"]) }), ["Ready", true]);
  assert.deepEqual(badge({ session: session([]) }), ["No checkpoint yet", false]);
  assert.deepEqual(badge({ session: null }), ["No checkpoint yet", false]);
  assert.deepEqual(badge({ session: session(["cp-1"]), revertPreviewAvailable: false }), [
    "Not supported by this server",
    false,
  ]);
});
