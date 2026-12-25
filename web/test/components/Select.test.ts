import assert from "node:assert/strict";
import { test } from "node:test";
import {
  click,
  findAll,
  labelled,
  type MountedNode,
  mountServer,
  mountWith,
  stubPage,
  textOf,
} from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { Select } = await load("/src/components/Select.tsx");

const options = (root: MountedNode) => findAll(root, (node) => node.props.role === "option");

test("a select has its options only while it is open", (t) => {
  stubPage(t);
  const chosen: string[] = [];
  const { root, dispose } = mountWith(nodes, Select, {
    value: "a",
    ariaLabel: "Letter",
    options: [
      { value: "a", label: "A" },
      { value: "b", label: "B", hint: "second" },
    ],
    onChange: (value: string) => chosen.push(value),
  });
  t.after(dispose);
  const trigger = labelled(root, "Letter");
  assert.equal(options(root).length, 0);
  click(trigger);
  assert.deepEqual(options(root).map(textOf), ["A", "Bsecond"]);
  assert.deepEqual(
    options(root).map((option) => option.props["aria-selected"]),
    [true, false],
  );
  click(options(root)[1]);
  assert.deepEqual([chosen, options(root).length, trigger.props["aria-expanded"]], [["b"], 0, false]);
});
