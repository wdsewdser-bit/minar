import assert from "node:assert/strict";
import { test } from "node:test";
import { normalizeThinking, thinkingBlocks, thinkingPreview } from "../../src/features/timeline/thinkingText.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";

// 线上：推理摘要各段首尾相连，标题挤成一行且粗体标记原样露出 / Live bug: summary parts ran together with raw bold markers.
const glued = "**正在检查工作区****我先检查工作区****Removing key**";

test("glued summary titles split into one bold heading per line", () => {
  assert.equal(normalizeThinking(glued), "**正在检查工作区**\n\n**我先检查工作区**\n\n**Removing key**");
  assert.deepEqual(thinkingBlocks(glued), [
    { kind: "heading", text: "正在检查工作区" },
    { kind: "heading", text: "我先检查工作区" },
    { kind: "heading", text: "Removing key" },
  ]);
});

test("each summary part keeps its title and body, even when the next title is glued to a sentence end", () => {
  const text = "**Inspecting workspace**\n\nI list the files first.**Removing key**\n\nDrop the stale key.";
  assert.deepEqual(thinkingBlocks(text), [
    { kind: "heading", text: "Inspecting workspace" },
    { kind: "text", text: "I list the files first." },
    { kind: "heading", text: "Removing key" },
    { kind: "text", text: "Drop the stale key." },
  ]);
});

test("inline bold inside a sentence is not turned into a heading", () => {
  const text = "Check the **config** file, then **restart** it.\nNext line.";
  assert.equal(normalizeThinking(text), text);
  assert.deepEqual(thinkingBlocks(text), [{ kind: "text", text }]);
});

test("text without markers passes through byte for byte", () => {
  const text = "  first line\r\n\n  second * star\n";
  assert.equal(normalizeThinking(text), text);
});

test("an unfinished streaming title does not break and the preview drops the markers", () => {
  assert.deepEqual(thinkingBlocks("**Done**\n\nbody\n**Tit"), [
    { kind: "heading", text: "Done" },
    { kind: "text", text: "body\n**Tit" },
  ]);
  assert.equal(thinkingPreview("**Done**\n\nbody\n**Tit", true), "Done");
  assert.equal(thinkingPreview("plain start\n**Tit", true), "Tit");
});

test("preview shows the first title when done and the latest title while streaming", () => {
  assert.equal(thinkingPreview(glued), "正在检查工作区");
  assert.equal(thinkingPreview(glued, true), "Removing key");
  assert.equal(
    thinkingPreview("After second tool: streaming reasoning.", true),
    "After second tool: streaming reasoning.",
  );
  assert.equal(thinkingPreview("x".repeat(100)).length, 81);
});

test("live text and thinking stay apart", () => {
  let s = createInitialState();
  s = reduceState(s, {
    type: "stream.snapshot",
    block: { session_id: "s", message_id: "m", rev: "1", text: "", reasoning: "first" },
  });
  s = reduceState(s, {
    type: "stream.snapshot",
    block: { session_id: "s", message_id: "m", rev: "2", text: "answer", reasoning: "first second" },
  });
  assert.equal(s.sessions.s.liveBlocks.m.reasoning, "first second");
  assert.equal(s.sessions.s.liveBlocks.m.text, "answer");
});
