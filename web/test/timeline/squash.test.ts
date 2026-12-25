import assert from "node:assert/strict";
import { test } from "node:test";
import { squashInfo, squashLabel } from "../../src/features/timeline/squash.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, setFoldOpen } = await ssrServer();
const { ReplayTimeline } = await load("/test/replay/ReplayTimeline.tsx");

const text = "已完成微事务 [#19174~#22031]:\n- 操作说明 (Rationale): x\n# not a heading";

test("a rewind_squash summary is recognized and gets a title for its fold", () => {
  const info = squashInfo({ role: "system", message_id: "squash_19174_22031", text });
  assert.deepEqual(info, { from: "19174", through: "22031", steps: 2858 });
  assert.equal(squashLabel(info!), "2858 folded steps #19174~#22031");
});

test("other messages are not folded; a matching id alone is enough", () => {
  assert.equal(squashInfo({ role: "assistant", text }), undefined);
  assert.equal(squashInfo({ role: "system", message_id: "m1", text: "hello" }), undefined);
  const byId = squashInfo({ role: "system", message_id: "squash_1_2", text: "[ref:abc]" });
  assert.equal(squashLabel(byId!), "2 folded steps #1~#2");
  assert.equal(squashLabel(squashInfo({ role: "system", message_id: "squash_x", text: "" })!), "Folded steps #?~#?");
});

test("a summary of earlier steps is one closed line that opens to its plain text", () => {
  const event = {
    event_id: "e1",
    seq: "1",
    gseq: "1",
    stream_id: "s",
    type: "message.finalized",
    data: { message_id: "squash_19174_22031", role: "system", text },
    at_ms: 1,
    event_version: 1,
  } as DurableEvent;
  const session = reduceState(createInitialState(), { type: "event.received", event }).sessions.s;
  const view = () => htmlOf(() => ReplayTimeline({ session }));
  const closed = view();
  assert.match(closed, /<details class="fold act squash-summary"><summary>/);
  assert.match(closed, /2858 folded steps #19174~#22031/);
  assert.doesNotMatch(closed, /not a heading/);
  setFoldOpen("msg:squash_19174_22031", true);
  assert.match(view(), /<pre class="fold-body">[^<]*\n# not a heading<\/pre>/, "no Markdown");
});
