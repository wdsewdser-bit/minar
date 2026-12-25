import assert from "node:assert/strict";
import { test } from "node:test";
import { inApp, SCENARIO_MS } from "../helpers/browser.ts";

test("the composer", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, keyboard, tab, seen, start }) => {
    const field = "document.querySelector('[aria-label=\"Message box\"]')";

    await t.test("without a connection a message can be written, and sending says why it stays here", async () => {
      await tab.resize(1440, 900);
      await start(`
        for (const method of ["turn.send", "turn.interrupt"]) backend.replies[method] = () => ({ seq: "3" });
        backend.addSession("one", "Session");
        backend.emit("one", "run.started", { input_ids: [] }, "r1")`);
      const stop = "document.querySelector('.stop-btn.active')";
      const sent =
        "backend.calls.filter((call) => call.method === 'turn.send').map((call) => call.params.content[0].text)";
      await seen(`${stop} && !${stop}.disabled`, "the running turn");
      await evaluate("backend.online = false; backend.dropConnections()");
      await seen(`${stop}.disabled`, "the lost connection");
      await evaluate(`${field}.focus()`);
      await keyboard.type("written offline");
      await keyboard.press("Enter");
      await seen("document.body.innerText.includes('Not sent: the connection is lost')", "the reason");
      assert.deepEqual([await evaluate(`${field}.value`), await evaluate(sent)], ["written offline", []]);
      await evaluate("backend.online = true; dispatchEvent(new Event('online')); undefined");
      await seen("!document.querySelector('.send-btn').disabled", "the connection");
      await keyboard.press("Enter");
      await seen(`${sent}.length`, "the message");
      assert.deepEqual(await evaluate(sent), ["written offline"]);
    });

    await t.test("pasted files are attached, and the text that comes with them stays text", async () => {
      await tab.resize(1440, 900);
      await start('backend.addSession("one", "Session")');
      /** True when the browser goes on and writes the text into the field. */
      const paste = (text: string, files: string[]) =>
        evaluate(`((data) => {
          if ("${text}") data.setData("text/plain", "${text}");
          for (const name of ${JSON.stringify(files)}) data.items.add(new File(["x"], name, { type: "text/plain" }));
          const event = new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true });
          return ${field}.dispatchEvent(event);
        })(new DataTransfer())`);
      const attached = (count: number) =>
        seen(`document.querySelectorAll('.attachment-card').length === ${count}`, `${count} files`);
      await seen(field, "the field");
      assert.equal(await paste("only text", []), true);
      await attached(0);
      assert.equal(await paste("", ["a.txt"]), false);
      await attached(1);
      assert.equal(await paste("a caption", ["b.txt", "c.txt"]), true);
      await attached(3);
    });

    await t.test("a session that runs on Claude takes task rules like any other", async () => {
      await tab.resize(1440, 900);
      await start(`
        let rule = null;
        backend.replies["provider.list"] = () => ({ items: [backend.provider({ kind: "claude-bridge" })] });
        backend.replies["session.get"] = () => ({ view_revision: "2", summary: { session_constraint: rule } });
        backend.replies["session.update"] = ({ patch }) => {
          const source = { device_id: "d-1", device_label: "Desk", seq: "2", at_ms: 1 };
          rule = { text: patch.session_constraint.text, applies_to: "native_api", source };
          return { seq: "2" };
        };
        backend.addSession("one", "Session")`);
      const button = (name: string) =>
        `[...document.querySelectorAll("button")].find((button) => button.innerText === "${name}" && !button.disabled)`;
      await seen(button("Task rules"), "the entry");
      await evaluate(`${button("Task rules")}.click()`);
      await seen("document.querySelector('.session-constraint-text:not(:read-only)')", "the field");
      await evaluate("document.querySelector('.session-constraint-text').focus()");
      await keyboard.type("Only read");
      await evaluate(`${button("Switch on")}.click()`);
      await seen("document.querySelector('[role=dialog]').innerText.includes('Set by Desk')", "the saved rules");
      assert.deepEqual(
        await evaluate(
          "backend.calls.filter((call) => call.method === 'session.update').map((call) => call.params.patch)",
        ),
        [{ session_constraint: { text: "Only read", confirmed: true } }],
      );
    });

    for (const running of [false, true]) {
      await t.test(`the bar of a phone stays in one row ${running ? "during a turn" : "between turns"}`, async () => {
        await tab.resize(360, 780);
        await start(`
          backend.models = ["a-model-whose-name-is-far-too-long-for-a-phone"];
          backend.replies["provider.list"] = () => ({ items: [backend.provider({ kind: "claude-bridge" })] });
          backend.replies["session.get"] = () => ({});
          backend.replies["session.subagents"] = () => ({ items: [
            { child_id: "child", child_session: true, name: "Scout", state: "running", brief: "Look around" },
          ] });
          backend.addSession("one", "Session");
          if (${running}) backend.emit("one", "run.started", { input_ids: [] }, "r1")`);
        if (running) await seen("document.querySelector('.stop-btn.active')", "the running turn");
        await seen("document.querySelector('.mt-pill:not(:disabled)')", "the model");
        /** Middles of everything visible that `selector` finds: one value when all of it is in one row. */
        const rows = (selector: string) =>
          evaluate(`[...new Set([...document.querySelectorAll("${selector}")].map((part) => part.getBoundingClientRect())
            .filter((box) => box.width).map((box) => Math.round((box.top + box.bottom) / 2)))]`);
        assert.equal((await rows(".composer-bar button")).length, 1);
        assert.equal(
          await evaluate("((bar) => bar.scrollWidth <= bar.clientWidth)(document.querySelector('.composer-bar'))"),
          true,
        );
        const size = (selector: string) =>
          evaluate(`((button) => [button.offsetWidth, button.offsetHeight])(document.querySelector("${selector}"))`);
        assert.deepEqual(await size(".send-btn"), [40, 40]);
        if (running) assert.deepEqual(await size(".stop-btn.active"), [36, 36]);
        assert.equal(
          await evaluate(`getComputedStyle(${field}).fontSize`),
          "16px",
          "a phone zooms into a field with smaller text",
        );
        if (running) {
          await seen("document.querySelector('.subagent-pill')", "the running child");
          assert.equal((await rows(".subagent-mobile-btn > *")).length, 1, "the button of the children");
        }
        const links = () =>
          evaluate(`[...document.querySelectorAll(".composer-status .status-link")].filter((link) => link.offsetWidth)
            .map((link) => [link.innerText, Math.ceil(link.getBoundingClientRect().right) <= innerWidth])`);
        await seen("document.querySelector('.composer-status .status-link[title*=subagents]')", "the children below");
        const children = [running ? "1 subagent running" : "Subagents", true];
        assert.deepEqual(await links(), [["Task rules", true], children, ["Quota", true]]);
        // Even a text that fills the row on its own leaves the quota where it is.
        await evaluate(
          "document.querySelector('.composer-status .status-link[title*=subagents]').textContent = 'x'.repeat(200)",
        );
        assert.deepEqual((await links()).at(-1), ["Quota", true]);
      });
    }
  });
});
