import assert from "node:assert/strict";
import { test } from "node:test";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createRenderEffect, createRoot } = await load("solid-js");
const { isFoldOpen, setFoldOpen } = await load("/src/lib/foldState.ts");

const { Fold } = await load("/src/components/Fold.tsx");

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

/** Mounts a fold and hands out what a click on its summary does. */
function mountFold(props: { id?: string; initial?: boolean }) {
  const made: string[] = [];
  const body = () => {
    made.push("body");
    return "正文";
  };
  const { root, dispose } = mountWith(nodes, Fold, {
    class: "raw",
    summary: "标题",
    ...props,
    get children() {
      return body();
    },
  });
  const details = () => findAll(root, (node) => node.tag === "details")[0];
  return {
    made,
    dispose,
    text: () => textOf(root),
    toggle: (open: boolean) => details().props.onToggle({ currentTarget: { open } }),
    open: () => details().props.open,
  };
}

test("a fold builds its body on the first look and keeps its state for a row that comes back", () => {
  const first = mountFold({ id: "row" });
  assert.deepEqual([first.text(), first.made.length, first.open()], ["标题", 0, false]);
  first.toggle(true);
  assert.deepEqual([first.text(), first.open()], ["标题正文", true]);
  first.dispose();
  const again = mountFold({ id: "row" });
  assert.equal(again.text(), "标题正文");
  again.toggle(false);
  assert.equal(again.text(), "标题");
});

test("a fold without an id forgets its state with its row", () => {
  const first = mountFold({});
  first.toggle(true);
  assert.equal(first.text(), "标题正文");
  first.dispose();
  assert.equal(mountFold({}).text(), "标题");
});

test("what the page opens by itself is no choice of the user", () => {
  const fold = mountFold({ id: "task", initial: true });
  assert.equal(fold.text(), "标题正文");
  fold.toggle(true);
  assert.equal(isFoldOpen("task"), false, "nothing was stored, so a task that ends later closes by itself");
  fold.toggle(false);
  assert.equal(mountFold({ id: "task", initial: true }).text(), "标题");
});
