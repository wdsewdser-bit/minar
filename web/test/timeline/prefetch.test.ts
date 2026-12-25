import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { prefetchReasonLabel } from "../../src/features/timeline/prefetch.ts";
import { runEvent } from "../helpers/events.ts";
import { visibleText } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, openTools } = await ssrServer();

const { toolActivity } = await load("/src/features/timeline/toolCalls.ts");

const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");

test("the phases of a search and its result are one card without codes", () => {
  const events = [
    runEvent(1, "prefetch.progress", {
      input_id: "i1",
      call_id: "prefetch-i1",
      phase: "local",
      state: "skipped",
      reason: "main_not_dearer",
      reason_code: "main_not_dearer",
      reason_label: "The main model costs no more than the subagent, so a prefetch saves nothing",
      authoritative: false,
    }),
    runEvent(2, "prefetch.completed", {
      input_id: "i1",
      action: "pass",
      reason_code: "not_needed",
      reason_label: "No prefetch needed",
      authoritative: true,
      slices: [],
    }),
    runEvent(3, "prefetch.timing", { input_id: "i1", action: "pass", decision_api_ms: 40 }),
  ];
  assert.equal(toolActivity(events).length, 1);
  openTools(events);
  const html = renderToString(() => ToolActivity({ events }));
  const text = visibleText(html);
  assert.match(text, /Prefetch No evidence was added · decision 40 ms/);
  assert.match(text, /Exact places nothing found Subagent skipped because of the cost/);
  assert.match(text, /The main model costs no more than the subagent, so a prefetch saves nothing/);
  assert(!html.includes("main_not_dearer"));
  assert(!/Search in the files · Finished/.test(text));
  openTools([{ data: { input_id: "i9" } }]);
  const injected = renderToString(() =>
    ToolActivity({
      events: [
        runEvent(1, "prefetch.completed", {
          input_id: "i9",
          action: "prefetch",
          slices: [{ path: "src/a.rs", start_line: 3, end_line: 9 }],
        }),
      ],
    }),
  );
  assert.match(visibleText(injected), /1 piece of code added/);
  assert.match(visibleText(injected), /src\/a\.rs lines 3–9/);
  assert.equal(prefetchReasonLabel({ reason: "rule:something new" }), "Skipped");
  assert.equal(prefetchReasonLabel({ reason_code: "unknown_price" }), "No prices known");
});

test("a finished search tells exact misses, ranked hits and skipped ones apart", () => {
  const stages = { exact_slices: 0, ranked_slices: 2, subagent_cost_reason: "main_not_dearer" };
  const events = [
    runEvent(1, "prefetch.completed", {
      input_id: "i1",
      action: "prefetch",
      stages,
      slices: [
        { path: "src/a.rs", start_line: 3, end_line: 5 },
        { path: "src/b.rs", start_line: 2, end_line: 4 },
      ],
    }),
  ];
  openTools([...events, { data: { input_id: "i2" } }]);
  const text = visibleText(renderToString(() => ToolActivity({ events })));
  assert.match(
    text,
    /Exact places nothing found Likely places 2 places found Subagent skipped because of the cost \(main_not_dearer\)/,
  );
  assert.match(text, /Result 2 pieces of code added/);
  assert(!text.includes("Not needed"));
  const negative = [
    runEvent(1, "prefetch.completed", { input_id: "i2", action: "pass", reason_code: "not_needed" }),
    runEvent(2, "prefetch.timing", { input_id: "i2", action: "pass", decision_api_ms: 40 }),
  ];
  assert.match(visibleText(renderToString(() => ToolActivity({ events: negative }))), /Result Not needed/);
});
