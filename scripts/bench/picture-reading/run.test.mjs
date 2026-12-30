import assert from "node:assert/strict";
import test from "node:test";
import { grade, pictures, QUESTIONS, question, STYLES, truth } from "./run.mjs";

test("every text has pictures and a legend in each style, and six lines to copy", () => {
  for (const [name, lines] of Object.entries(QUESTIONS)) {
    for (const style of Object.keys(STYLES)) {
      assert.ok(pictures(name, style).length > 0, name + " " + style);
      assert.match(question(name, style), /A white number on a navy box is the number at the start of a line/);
    }
    const texts = Object.values(truth(name));
    assert.ok(texts.length === lines.length && texts.every((text) => text.length > 20), name);
  }
});

test("a line counts only when every character is right", () => {
  const lines = truth("code-1");
  assert.equal(grade("code-1", "Here: " + JSON.stringify(lines)).right, 6);
  assert.deepEqual(
    grade("code-1", JSON.stringify({ ...lines, 19: lines[19] + ";" })).wrong.map((line) => line.n),
    ["19"],
  );
  assert.equal(grade("code-1", "I cannot read the picture.").right, 0);
});
