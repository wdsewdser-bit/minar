import assert from "node:assert/strict";
import { test } from "node:test";
import { slotInitiallyMounted } from "../../src/features/timeline/renderWindow.ts";
import { runEvent } from "../helpers/events.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

test("the search reaches old messages and shows a part where it was written", async () => {
  const { loadedMessageRows } = await load("/src/features/timeline/SessionFind.tsx");
  const ids = Array.from({ length: 80 }, (_, i) => "u" + i);
  const messages = new Map(ids.map((slot) => [slot, { text: "question " + slot }]));
  messages.set("reply", { text: "far answer" });
  const parts = [
    runEvent(2, "message.part", { message_id: "reply", text: "far " }),
    runEvent(3, "message.part", { message_id: "reply", text: "answer" }),
  ];
  const rows = loadedMessageRows([...ids, "reply"], messages, new Set(["reply"]), new Map([["u0", parts]]), new Map());
  assert.equal(slotInitiallyMounted(0, ids.length), false);
  assert.deepEqual(rows.slice(0, 2), [
    { slot: "u0", text: "question u0" },
    { slot: "u0", part: "2", text: "far answer" },
  ]);
  assert.equal(rows.length, 81);
});
