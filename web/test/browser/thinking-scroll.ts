import assert from "node:assert/strict";
import test from "node:test";
import { inBrowser, SCENARIO_MS } from "../helpers/browser.ts";

test("streamed thinking retains its open fold and scroll through replay and completion", {
  timeout: SCENARIO_MS,
}, async (t) => {
  await inBrowser(t, "test/replay/thinking-scroll.tsx", async (evaluate) => {
    assert.deepEqual(await evaluate("window.replayTurnClocks()"), { turns: 21, running: 1, idle: 0 });
    const report = await evaluate("window.replayThinkingScroll()");
    t.diagnostic(JSON.stringify(report));
    assert.deepEqual(
      report.map((r: { step: string; marks: { open: boolean; top: number }[] }) => [
        r.step,
        ...r.marks.map((m) => [m.open, m.top]),
      ]),
      [
        ["before handoff", [true, 430]],
        ["first durable part", [true, 430]],
        ["next request", [true, 430], [true, 275]],
        ["resync with earlier tool", [true, 430], [true, 275]],
        ["durable completion", [true, 430], [true, 275]],
        ["before legacy completion", [true, 430]],
        ["legacy completion", [true, 430]],
        ["before short handoff", [true, 430]],
        ["short durable prefix", [true, 430]],
        ["prefix caught up", [true, 430]],
      ],
    );
    assert.deepEqual(
      report[3].marks.map((m: { samePre: boolean; sameDetails: boolean }) => [m.samePre, m.sameDetails]),
      [
        [true, true],
        [true, true],
      ],
    );
    assert.deepEqual(
      report[4].marks.map((m: { samePre: boolean; sameDetails: boolean }) => [m.samePre, m.sameDetails]),
      [
        [true, true],
        [true, true],
      ],
    );
  });
});
