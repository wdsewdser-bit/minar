import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, SCENARIO_MS, until } from "../helpers/browser.ts";

test("a session with 300 turns", { timeout: SCENARIO_MS }, async (t) => {
  await inBrowser(t, "test/replay/long-session.tsx", async (evaluate, _keyboard, tab) => {
    const seen = (expression: string, label: string) => until(() => evaluate(expression), label);
    const scroller = "document.querySelector('#long-scroll')";
    const slot = (id: string, state = "") => `!!document.querySelector('${state}[data-message-id=${id}]')`;
    const placeholder = (id: string) => slot(id, ".msg-slot-idle");
    const toEnd = () => evaluate(`${scroller}.scrollTop = ${scroller}.scrollHeight`);
    const atEnd = `${scroller}.scrollHeight - ${scroller}.clientHeight - ${scroller}.scrollTop <= 2`;
    const scrollTo = (id: string, block: string) =>
      evaluate(`document.querySelector('[data-message-id=${id}]').scrollIntoView({ block: '${block}' })`);

    for (const [width, height] of [
      [1366, 880],
      [375, 812],
    ]) {
      await t.test(`only messages near the view are rendered, at ${width} px`, async () => {
        await tab.resize(width, height);
        await tab.reload();
        await seen(`${slot("u299", "article")}`, "the last turn");
        await toEnd();
        await seen(placeholder("u100"), "placeholders far above");
        const rendered = await evaluate("document.querySelectorAll('.msg-slot[data-slot=live]').length");
        const slots = await evaluate("document.querySelectorAll('.msg-slot').length");
        assert.ok(slots >= 599 && rendered < 120, `${rendered} of ${slots} rendered`);
        await seen(atEnd, "the end stays in view");

        // The last turn was cut off by the token limit.
        assert.match(await evaluate("document.querySelector('.turn-truncated').textContent"), /The answer was cut/);
        await evaluate(
          "[...document.querySelectorAll('button')].find((b) => b.textContent.trim() === 'Continue').click()",
        );
        assert.equal(await evaluate("probe.continues"), 1);
        assert.equal(await evaluate("document.querySelectorAll('.flow-group .tl-mark').length"), 4);
      });

      await t.test(`the view follows the end through a growing group and new turns, at ${width} px`, async () => {
        await evaluate("document.querySelector('.flow-group > summary').click()");
        await seen("document.querySelector('.flow-group[open] .flow-group-body')", "the open tool group");
        await toEnd();
        await seen(atEnd, "the end");
        await evaluate("probe.appendTurn()");
        await seen(slot("nu1"), "the new turn");
        await evaluate("new Promise((done) => setTimeout(done, 200))");
        assert.equal(await evaluate(atEnd), true, "placeholders that are rendered above do not stop the following");
      });

      await t.test(`a jump renders the message and keeps open folds, at ${width} px`, async () => {
        assert.equal(await evaluate(placeholder("u120")), true);
        assert.equal(await evaluate("probe.reveal('u120')"), "ARTICLE");

        const group = "[...document.querySelectorAll('.flow-group')].find((g) => g.textContent.includes('中段'))";
        const groupOpen = `!!${group}?.open && ${group}.textContent.includes('中段搜索')`;
        await scrollTo("u100", "start");
        await seen(group, "the tool group in the middle");
        await evaluate(`${group}.querySelector(':scope > summary').click()`);
        await seen(groupOpen, "the open group");
        await toEnd();
        await seen(placeholder("u100"), "the group is unmounted");
        await scrollTo("u100", "start");
        await seen(groupOpen, "the group is open again");

        assert.equal(await evaluate(placeholder("u150")), true);
        await scrollTo("u150", "center");
        await seen(
          `(({ top, bottom } = { top: 1e9, bottom: 0 }) => bottom > 0 && top < innerHeight)(
            document.querySelector('article[data-message-id=u150]')?.getBoundingClientRect())`,
          "the message is in view",
        );

        await evaluate(`${scroller}.scrollTop = 0`);
        await seen(slot("u0", "article"), "the first message");
        await evaluate("new Promise((done) => setTimeout(done, 150))");
        const top = await evaluate(`${scroller}.scrollTop`);
        assert.ok(top < 600, `the first message stays in view, scrolled by ${top}`);
      });
    }

    await t.test("the search of a session finds messages that are not rendered", async () => {
      await tab.resize(1366, 880);
      await tab.reload();
      await seen("window.probe", "the page");
      await evaluate("probe.setFinding(true)");
      await seen(placeholder("u100"), "a distant placeholder");
      const find = (text: string) =>
        evaluate(`((input) => {
          input.value = "${text}";
          input.dispatchEvent(new Event("input", { bubbles: true }));
        })(document.querySelector(".session-find input"))`);
      const found = "document.querySelector('.history-jump-focus')";
      await find("中段回答");
      await seen(`${found}?.textContent.includes('中段回答')`, "a part in the middle of a turn");
      await seen(
        "document.querySelector('[data-message-id=u299]').getBoundingClientRect().top > innerHeight + 1600",
        "the end is far away",
      );
      // The last turns stay rendered. They are let go when newer turns take their place.
      await evaluate("for (let i = 0; i < 4; i++) probe.appendTurn()");
      await seen(placeholder("u299"), "the former last turn is unmounted");
      await find("问题 29");
      await seen(slot("u29", ".history-jump-focus"), "the first match");
      await evaluate("document.querySelector('.session-find [aria-label=Next]').click()");
      await seen(slot("u290", ".history-jump-focus"), "the next match");
      await evaluate("document.querySelector('.session-find [aria-label=\"Close the search\"]').click()");
      assert.equal(await evaluate("!document.querySelector('.session-find')"), true);
    });
  });
});
