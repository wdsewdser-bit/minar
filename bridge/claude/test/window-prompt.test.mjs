// The first prompt of a new context window: the images of the old one, the updates of the team, and its size.

import assert from "node:assert/strict";
import { test } from "node:test";
import { AUTO_CONTINUATION, CONTINUATION, exercise, pixel } from "./window-fixture.mjs";

test("candidate commit carries only UTF-8 text size and number of submitted images", async () => {
  const { ops } = await exercise({ automatic: true, withImage: true });
  const metric = ops.find((op) => op.op === "commit").first_sdk_request;
  assert.deepEqual(metric, {
    text_utf8_bytes: Buffer.byteLength(AUTO_CONTINUATION),
    image_count: 1,
  });
});

const textBlock = (text) => ({ type: "text", text });
const request = textBlock("Original request, replaced by the prepared handoff");
const continuation = textBlock(CONTINUATION);
const previous = textBlock("[Image from an earlier message, not part of this one]");
const toolShot = (path) =>
  textBlock(`[Image produced by the assistant's tools earlier, not sent by the user: ${path}]`);

test("rollover keeps every image origin and original position, not duplicate pixel blocks", async () => {
  // The provider combines a request with optional origin labels and image blocks.
  const second = { ...pixel, source: { ...pixel.source, data: "c2Vjb25k" } };
  const inputPrompt = [
    request,
    previous,
    pixel,
    toolShot("甲.png"),
    structuredClone(pixel),
    toolShot("乙.png"),
    second,
    toolShot("丙.png"),
    structuredClone(second),
  ];
  const before = structuredClone(inputPrompt);
  const teamText = "[Team updates]\n已有结论 🧪";
  const run = await exercise({ inputPrompt, teamText });
  assert.deepEqual(run.ordinaryPrompts, [before]);
  assert.deepEqual(inputPrompt, before);
  const references = [
    previous,
    textBlock("[Original image #1]"),
    pixel,
    toolShot("甲.png"),
    textBlock("[Original image #2: same bytes as #1]"),
    toolShot("乙.png"),
    textBlock("[Original image #3]"),
    second,
    toolShot("丙.png"),
    textBlock("[Original image #4: same bytes as #3]"),
  ];
  assert.deepEqual(run.candidatePrompts, [[continuation, ...references, textBlock("\n\n" + teamText)]]);
  const referenceBytes = references.reduce((n, block) => n + Buffer.byteLength(block.text ?? ""), 0);
  const teamBytes = Buffer.byteLength("\n\n" + teamText);
  assert.deepEqual(run.ops.find((op) => op.op === "commit").first_sdk_request, {
    text_utf8_bytes: Buffer.byteLength(continuation.text) + referenceBytes + teamBytes,
    image_count: 2,
    image_reference_bytes: referenceBytes,
    team_bytes: teamBytes,
  });
});

test("resumed child keeps history, tool and current image slots; failed resume sends the original turn", async () => {
  const inputPrompt = [request, previous, pixel, toolShot("duplicate.png"), pixel, pixel];
  const options = { inputPrompt, resumed: true, resumeInputTokens: 1000 };
  const run = await exercise(options);
  assert.deepEqual(run.candidatePrompts, [
    [
      continuation,
      previous,
      textBlock("[Original image #1]"),
      pixel,
      toolShot("duplicate.png"),
      textBlock("[Original image #2: same bytes as #1]"),
      textBlock("[Original image #3: same bytes as #1]"),
    ],
  ]);
  assert.equal(run.ops.find((op) => op.op === "commit").first_sdk_request.image_count, 1);
  const failed = await exercise({ ...options, failCandidate: true });
  assert.deepEqual(failed.ordinaryPrompts, [inputPrompt]);
  assert.deepEqual(failed.candidatePrompts, run.candidatePrompts);
});

test("handoff retains unique origins, mismatched MIME and unknown image metadata verbatim", async () => {
  const attachments = [
    previous,
    pixel,
    { ...pixel, source: { ...pixel.source, media_type: "image/jpeg" } },
    { ...pixel, caption: "specific meaning" },
    { ...pixel, source: { ...pixel.source, extra: "must remain" } },
  ];
  const run = await exercise({ inputPrompt: [request, ...attachments], automatic: true });
  assert.deepEqual(run.candidatePrompts[0].slice(1), attachments);
  const metrics = run.ops.find((op) => op.op === "commit").first_sdk_request;
  assert.equal(metrics.image_count, 4);
  assert.equal(metrics.image_reference_bytes, Buffer.byteLength(previous.text));
});

test("image-only input keeps the first image and recreates references exactly once per candidate", async () => {
  const run = await exercise({ inputPrompt: [pixel, pixel], failCandidate: true, retryHard: true });
  const expected = [
    continuation,
    textBlock("[Original image #1]"),
    pixel,
    textBlock("[Original image #2: same bytes as #1]"),
  ];
  assert.deepEqual(run.candidatePrompts, [expected, expected]);
  assert.deepEqual(run.ordinaryPrompts[0], [pixel, pixel]);
});

test("commit keeps optional metrics at 2 MiB and drops only metrics one byte over", async () => {
  const cap = 2 * 1024 * 1024;
  const first_sdk_request = {
    text_utf8_bytes: Buffer.byteLength(AUTO_CONTINUATION),
    image_count: 0,
  };
  const wire = (system_prompt) => ({
    op: "commit",
    native: "new-native",
    token: "proposal-1",
    system_prompt,
    first_sdk_request,
  });
  const bytes = (body) => Buffer.byteLength(JSON.stringify(body), "utf8");
  // Multi-byte and escaping characters make JS string length differ from wire bytes.
  const prefix = '中💡"\n';
  const atLimit = prefix + "x".repeat(cap - bytes(wire(prefix)));
  for (const over of [0, 1]) {
    const systemPrompt = atLimit + "x".repeat(over);
    assert.equal(bytes(wire(systemPrompt)), cap + over);
    const { ops } = await exercise({ automatic: true, systemPrompt, commitBodyLimit: cap });
    const commits = ops.filter((op) => op.op === "commit");
    assert.equal(commits.length, 1);
    const expected = wire(systemPrompt);
    if (over) delete expected.first_sdk_request;
    assert.deepEqual(commits[0], expected);
  }
});

test("rollover appends the pending team offer once; empty mailbox leaves original first request unchanged", async () => {
  const marker = "[Team updates]\n接口使用 UTF-8 🧪";
  const plain = await exercise({ withImage: true });
  const empty = await exercise({ withImage: true, teamText: "" });
  const offered = await exercise({ withImage: true, teamText: marker });
  assert.deepEqual(empty.candidatePrompts, plain.candidatePrompts);
  assert.deepEqual(offered.candidatePrompts, [[...plain.candidatePrompts[0], { type: "text", text: "\n\n" + marker }]]);
  const sent = offered.teamOps;
  assert.deepEqual(sent, [{ op: "offer_window" }, { op: "sent", through: 9 }, { op: "offer" }]);
  const commit = (run) => run.ops.find((op) => op.op === "commit");
  assert.equal(commit(offered).system_prompt, commit(plain).system_prompt);
  assert.deepEqual(commit(empty).first_sdk_request, commit(plain).first_sdk_request);
  const suffix = Buffer.byteLength("\n\n" + marker);
  assert.deepEqual(commit(offered).first_sdk_request, {
    image_count: 1,
    team_bytes: suffix,
    text_utf8_bytes: commit(plain).first_sdk_request.text_utf8_bytes + suffix,
  });
});

test("startup failure re-offers the update on the next candidate, not on the old resumed prompt", async () => {
  const marker = "[Team updates]\nFollow the published synthetic contract.";
  const run = await exercise({ failCandidate: true, retryHard: true, teamText: marker });
  assert.deepEqual(run.teamOps, [
    { op: "offer_window" },
    { op: "offer_window" },
    { op: "sent", through: 9 },
    { op: "offer" },
  ]);
  assert.equal(run.candidatePrompts.length, 2);
  assert.deepEqual(run.candidatePrompts[0], run.candidatePrompts[1]);
  assert.equal(JSON.stringify(run.candidatePrompts[1]).split(marker.split("\n")[1]).length, 2);
});

test("rejected activation does not consume an offer even when the model answered", async () => {
  const run = await exercise({ rejectCommit: true, teamText: "[Team updates]\nSynthetic decision" });
  assert.deepEqual(run.teamOps, [{ op: "offer_window" }]);
});

test("the pictures of the overview stand behind the request and before the images of the old window", async () => {
  const label = textBlock("The pictures show the work so far.");
  const page = { ...pixel, source: { ...pixel.source, data: "cGFnZQ==" } };
  const plain = await exercise({ pictures: [label, page] });
  assert.deepEqual(plain.candidatePrompts, [[continuation, label, page]]);
  const run = await exercise({ inputPrompt: [request, previous, pixel], pictures: [label, page] });
  assert.deepEqual(run.candidatePrompts, [[continuation, label, page, previous, pixel]]);
  assert.equal(run.ops.find((op) => op.op === "commit").first_sdk_request.image_count, 2);
});
