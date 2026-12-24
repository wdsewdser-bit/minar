import assert from "node:assert/strict";
import { test } from "node:test";
import { mountServer } from "./mountNodes.ts";

const { load } = await mountServer();
const { createRenderEffect, createRoot } = await load("solid-js");
const { isFoldOpen, setFoldOpen } = await load("/src/uiCore.ts");

/** Notes every state that a row on the page shows. */
function reader(id: string) {
  const seen: boolean[] = [];
  const leave: () => void = createRoot((dispose: () => void) => {
    createRenderEffect(() => seen.push(isFoldOpen(id)));
    return dispose;
  });
  return { seen, leave };
}

test("a fold tells its own readers and keeps its state while no row shows it", () => {
  const first = reader("one");
  const second = reader("one");
  const other = reader("two");
  setFoldOpen("one", true);
  setFoldOpen("one", true);
  first.leave();
  setFoldOpen("one", false);
  assert.deepEqual([first.seen, second.seen, other.seen], [[false, true], [false, true, false], [false]]);

  setFoldOpen("one", true);
  second.leave();
  const later = reader("one");
  setFoldOpen("one", false);
  assert.deepEqual(later.seen, [true, false], "a row that comes back shows the state and follows it");
  assert.equal(isFoldOpen("two", true), true, "the caller decides about a fold that nobody touched");
});
