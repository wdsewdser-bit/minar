import assert from "node:assert/strict";
import { test } from "node:test";
import { click, mountServer, mountWith } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { Toggle } = await load("/src/components/Toggle.tsx");

test("a switch shows what was asked for while it is saved, and then what is true", async (t) => {
  const [checked, setChecked] = createSignal(false);
  const saves: { on: boolean; finish: (saved: boolean) => void }[] = [];
  const { root, dispose } = mountWith(nodes, Toggle, {
    label: "Keep warm",
    get checked() {
      return checked();
    },
    onChange: (on: boolean) =>
      new Promise((resolve) => {
        saves.push({
          on,
          finish: (saved) => {
            if (saved) setChecked(on);
            resolve(undefined);
          },
        });
      }),
  });
  t.after(dispose);
  const toggle = root.children[0];
  const shown = () => toggle.props["aria-checked"];
  const settle = () => new Promise((resolve) => setImmediate(resolve));

  assert.equal(shown(), false);
  click(toggle);
  click(toggle);
  assert.equal(shown(), true);
  assert.deepEqual(
    saves.map(({ on }) => on),
    [true],
    "a second press waits for the first",
  );
  saves[0].finish(false);
  await settle();
  assert.equal(shown(), false, "nothing was saved");

  click(toggle);
  saves[1].finish(true);
  await settle();
  assert.equal(shown(), true);
});
