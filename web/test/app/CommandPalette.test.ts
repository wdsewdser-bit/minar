import assert from "node:assert/strict";
import { test } from "node:test";
import { findAll, mountServer, mountWith } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();

const { CommandPalette } = await load("/src/app/CommandPalette.tsx");

test("the arrow keys keep the chosen command in view", () => {
  const items = Array.from({ length: 30 }, (_, i) => ({
    id: `c${i}`,
    label: `Command ${i}`,
    category: "Command",
    onSelect: () => {},
  }));
  const { root, dispose } = mountWith(nodes, CommandPalette, { items, onClose: () => {} });
  Object.assign(findAll(root, (node) => node.tag === "input")[0], { focus: () => {} });
  const dialog = findAll(root, (node) => node.props.role === "dialog")[0];
  const options = findAll(root, (node) => node.props.role === "option");
  const shown: number[] = [];
  // The row around an option holds the heading of its group too.
  options.forEach(({ parent: node }, i) => {
    Object.assign(node ?? {}, {
      scrollIntoView: (how: { block: string }) => {
        assert.equal(how.block, "nearest");
        shown.push(i);
      },
    });
  });
  for (const key of ["ArrowDown", "ArrowDown", "ArrowUp", "ArrowUp", "ArrowUp"])
    dialog.props.onKeyDown({ key, preventDefault: () => {} });
  assert.deepEqual(shown, [1, 2, 1, 0, 29]);
  assert.equal(options[29].props["aria-selected"], true);
  dispose();
});
