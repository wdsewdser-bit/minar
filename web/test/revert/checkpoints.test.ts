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
    const card = findAll(root, (node) => node.props.class === "panel-card" && textOf(node).startsWith("三向回退"))[0];
    const found = findAll(card, (node) => String(node.props.class).startsWith("micro-badge"))[0];
    dispose();
    return [textOf(found), String(found.props.class).includes("ok")];
  };
  assert.deepEqual(badge({ session: session(["cp-1"]) }), ["就绪", true]);
  assert.deepEqual(badge({ session: session([]) }), ["还没有检查点", false]);
  assert.deepEqual(badge({ session: null }), ["还没有检查点", false]);
  assert.deepEqual(badge({ session: session(["cp-1"]), revertPreviewAvailable: false }), ["当前服务不支持", false]);
});
