import assert from "node:assert/strict";
import { test } from "node:test";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { createContentReaders } = await load("/src/app/createContentReaders.ts");
const { Thinking } = await load("/src/features/timeline/Thinking.tsx");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

test("a content read ends when the server names an offset that does not advance", async () => {
  let asked = 0;
  const { loadToolContent, loadChildMessageContent } = createContentReaders({
    client: {
      initResult: {},
      call: async () => {
        if (++asked > 5) throw new Error("asked for the same part again");
        return { text: "x", next_offset: 1 };
      },
    },
  });
  await assert.rejects(loadToolContent("one", "1"), /Invalid content offset/);
  assert.equal(asked, 2);
  asked = 0;
  await assert.rejects(loadChildMessageContent("one", "m1"), /Invalid content offset/);
  assert.equal(asked, 2);
});

test("a full reasoning text that could not be loaded can be asked for again", async () => {
  const [deferred, setDeferred] = createSignal(true);
  const answers = [false, true];
  const { root, dispose } = mountWith(nodes, Thinking, {
    reasoning: "The start",
    get deferred() {
      return deferred();
    },
    onLoadFull: async () => {
      await Promise.resolve();
      const ok = answers.shift();
      if (ok) setDeferred(false);
      return { ok };
    },
  });
  const [fold] = findAll(root, (node) => node.tag === "details");
  fold.props.onToggle({ currentTarget: { open: true } });
  assert.match(textOf(root), /\(Only the beginning\. The rest is loading…\)/);
  await settle();
  assert.doesNotMatch(textOf(root), /Loading earlier turns…/);
  const [retry] = findAll(root, (node) => node.tag === "button");
  assert.equal(textOf(retry), "Try again");
  retry.props.onClick();
  assert.match(textOf(root), /\(Only the beginning\. The rest is loading…\)/);
  await settle();
  assert.equal(answers.length, 0);
  assert.doesNotMatch(textOf(root), /only the start is shown/);
  dispose();
});
