import assert from "node:assert/strict";
import test from "node:test";
import { inBrowser, until } from "./browser.ts";

test("streamed thinking retains its open fold and scroll through replay and completion", {
  timeout: 35000,
}, async (t) => {
  await inBrowser(t, "test/replay/thinking-scroll.tsx", async (evaluate) => {
    await until(
      () => evaluate("typeof window.replayThinkingScroll === 'function'").catch(() => false),
      "stream replay fixture",
    );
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

test("device actions, appearance preview, windowed find and reload history", { timeout: 35000 }, async (t) => {
  await inBrowser(t, "test/review-browser.html", async (evaluate) => {
    await until(() => evaluate("!!window.probe").catch(() => false), "settings fixture");
    const click = (selector: string) => evaluate(`document.querySelector('${selector}').click()`);
    await click("[data-section=devices]");
    assert.deepEqual(await evaluate("[probe.deviceReads, probe.pairRequests]"), [1, 0]);
    await click(".device-panel .btn-primary");
    assert.equal(await evaluate("probe.pairRequests"), 1);

    await click("[data-section=appearance]");
    const appearance = () =>
      evaluate(
        "[document.documentElement.dataset.theme, document.documentElement.dataset.accent, localStorage.getItem('harness.theme'), localStorage.getItem('harness.accent')]",
      );
    const saved = await appearance();
    await click("[aria-label=主题] button:nth-child(2)");
    await click("[data-swatch=indigo] input");
    assert.deepEqual(await appearance(), ["light", "indigo", null, null]);
    await click(".savebar .btn-secondary");
    assert.deepEqual(await appearance(), saved);
    await click("[aria-label=主题] button:nth-child(2)");
    await click("[data-swatch=indigo] input");
    await click(".savebar .btn-primary");
    assert.deepEqual(await appearance(), ["light", "indigo", "light", "indigo"]);

    await evaluate("probe.setMode('long'); probe.setFinding(true)");
    await until(() => evaluate("!!document.querySelector('.msg-slot-idle[data-message-id=u100]')"), "distant slot");
    const find = (text: string) =>
      evaluate(`(() => {
      const input = document.querySelector('.session-find input');
      input.value = '${text}'; input.dispatchEvent(new Event('input', { bubbles: true }));
    })()`);
    await find("中段回答");
    await until(
      () => evaluate("document.querySelector('.history-jump-focus')?.textContent.includes('中段回答')"),
      "reveal part",
    );
    await until(
      () =>
        evaluate("document.querySelector('[data-message-id=u299]').getBoundingClientRect().top > innerHeight + 1600"),
      "pinned tail far away",
    );
    await evaluate("for (let i = 0; i < 4; i++) probe.appendTurn()");
    await until(
      () => evaluate("!!document.querySelector('.msg-slot-idle[data-message-id=u299]')"),
      "released tail unmount",
    );
    await find("问题 29");
    await until(() => evaluate("!!document.querySelector('.history-jump-focus[data-message-id=u29]')"), "first match");
    await click(".session-find [aria-label=下一个]");
    await until(() => evaluate("!!document.querySelector('.history-jump-focus[data-message-id=u290]')"), "next match");
    await click(".session-find [aria-label=关闭查找]");
    assert.equal(await evaluate("!!document.querySelector('.session-find')"), false);

    await evaluate("probe.setMode('modal'); history.replaceState({base:true}, '')");
    await click("#background");
    await click("#logout");
    assert.ok(await evaluate("history.state.minarModal"));
    await evaluate("location.reload()");
    await until(
      () => evaluate("!!window.probe && !!history.state?.base && !history.state?.minarModal").catch(() => false),
      "reload skips both modal entries",
    );
  });
});
