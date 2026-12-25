import assert from "node:assert/strict";
import { test } from "node:test";
import { splitSubagents } from "../../src/features/subagents/subagents.ts";
import type { SubagentItem } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { SubagentButtons } = await load("/src/features/subagents/SubagentButtons.tsx");

test("the badge and the list count the same subagents", () => {
  const items = [
    { state: "running" },
    { state: "completed" },
    { state: "running" },
    { state: "interrupted" },
  ] as SubagentItem[];
  const g = splitSubagents(items);
  assert.equal(g.running.length, 2);
  assert.equal(g.finished.length, 2);
  const mobile = (running: number) => htmlOf(() => SubagentButtons({ running, total: 22, onOpen() {} }));
  const html = mobile(9);
  const btn = html.slice(html.indexOf("subagent-mobile-btn"));
  assert.match(btn, /class="subagent-pill">9</);
  assert.doesNotMatch(btn.slice(0, btn.indexOf("</button>")), />Subagent</, "mobile button shows icon + badge only");
  assert.match(html, /aria-label="Subagents: 9 running, 22 in all"/);
  assert.doesNotMatch(mobile(0), /subagent-pill/);
});
