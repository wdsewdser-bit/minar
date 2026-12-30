// What a rewrite of the transcript does beside the change that it was asked for.

import assert from "node:assert/strict";
import { appendFileSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { rewriteAfterBatch } from "../transcript-rewrite.mjs";
import { answer, call, jsonl, OTHER, stopNote, transcript } from "./rewrite-fixture.mjs";

const batch = (file) => ({ file, ids: ["one"], kind: "test", timeoutMs: 1_000 });
const left = (file) =>
  readFileSync(file, "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line))
    .map((row) => row.uuid ?? [row.type, row.leafUuid]);

test("a line that the CLI writes while it ends is not lost", async (t) => {
  const file = transcript(t, [OTHER, call("one", "a()"), answer("one"), ...stopNote("u-one")]);
  let attempts = 0;
  const beforeRename = () => attempts++ || appendFileSync(file, jsonl([{ type: "mode" }]));
  await rewriteAfterBatch({ ...batch(file), beforeRename }, (lines) => lines.slice(1));
  assert.equal(attempts, 2);
  assert.deepEqual(left(file), ["a-one", "u-one", "note", ["last-prompt", "note"], ["mode", undefined]]);
});

test("the note about this stop becomes an answer that is never sent, also when it comes late", async (t) => {
  const [earlier] = stopNote("u-a");
  const before = [call("a", "a()"), answer("a"), { ...earlier, uuid: "earlier" }];
  const file = transcript(t, [OTHER, ...before, call("one", "b()"), answer("one")]);
  setTimeout(() => appendFileSync(file, jsonl(stopNote("u-one"))), 20);
  await rewriteAfterBatch(batch(file), () => null);
  assert.deepEqual(left(file), ["first", "a-a", "u-a", "earlier", "a-one", "u-one", "note", ["last-prompt", "note"]]);
  const rows = readFileSync(file, "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  const [first, note] = ["earlier", "note"].map((uuid) => rows.find((row) => row.uuid === uuid));
  assert.equal(first.attachment.type, "hook_stopped_continuation", "a request has had it");
  assert.deepEqual(
    [note.type, note.isVirtual, note.attachment, note.parentUuid, note.message.model],
    ["assistant", true, undefined, "u-one", "<synthetic>"],
  );
});
