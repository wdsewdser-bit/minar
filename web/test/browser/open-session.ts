import assert from "node:assert/strict";
import { test } from "node:test";
import { inApp, SCENARIO_MS } from "../helpers/browser.ts";

test("what belongs to the open session", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, tab, seen, start }) => {
    const open = "document.querySelector('.session-row.on')?.dataset.sessionId";
    const dialog = "document.querySelector('[role=dialog]')";
    const press = async (button: string, label: string) => {
      await seen(button, label);
      await evaluate(`${button}.focus(); ${button}.click()`);
    };

    await t.test("requests of another session are counted, and the inbox opens that session", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.replies["permission.inbox"] = () => ({
          as_of_ms: Date.now(),
          truncated: false,
          items: [
            { session_id: "hidden", title: "Waiting session", pending_count: 2, next_expires_at_ms: Date.now() + 60_000 },
          ],
        });
        backend.addSession("one", "Open session")`);
      const inbox = "document.querySelector('[aria-label^=\"Waiting for approval\"]')";
      await seen(`${inbox}?.ariaLabel.includes(": 2")`, "the number of requests");
      await press("document.querySelector('.global-actions .foot-btn')", "the button of the settings");
      await seen("document.querySelector('.back-link')", "the settings page");
      await press(inbox, "the inbox button");
      await press(
        `[...document.querySelectorAll("[role=dialog] button")].find((b) => b.innerText.includes("Waiting session"))`,
        "the waiting session",
      );
      await seen(`${open} === "hidden"`, "the session, which was not in the list before");
      assert.equal(await evaluate(`!${dialog}`), true, "the inbox is closed");
    });

    await t.test("the time of a message and what can be done with it share a line", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.addSession("one", "Session");
        backend.emit("one", "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "Look" })`);
      await seen("document.querySelector('.msg-user .msg-time')", "the message");
      const middle = (part: string) =>
        `(({ top, bottom }) => (top + bottom) / 2)(document.querySelector(".msg-user ${part}").getBoundingClientRect())`;
      assert.ok(await evaluate(`Math.abs(${middle(".msg-time")} - ${middle(".hover-ops")}) < 2`));
    });

    await t.test("the receipt of a turn closes with its session", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.replies["usage.receipt"] = () => new Promise(() => {});
        backend.addSession("one", "Other session");
        backend.addSession("two", "Finished session");
        backend.emit("two", "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "Look" });
        backend.emit("two", "run.started", { input_ids: ["i1"] }, "r1");
        backend.emit("two", "message.finalized", { message_id: "a1", role: "assistant", text: "Done" }, "r1");
        backend.emit("two", "run.finished", { reason: "completed" }, "r1")`);
      await press("document.querySelector('.usage-detail-link')", "the link to the receipt");
      await seen(`${dialog}?.innerText.includes("Usage of this turn")`, "the receipt");
      await press("document.querySelector('[data-session-id=one] .session-main')", "the other session");
      await seen(`!${dialog}`, "the closed receipt");
      assert.equal(await evaluate(open), "one");
    });

    await t.test("a draft kept in this browser comes back for the same device only", async () => {
      const kept = `localStorage['minar.localDrafts.v1.["epoch","device"]']`;
      const field = "document.querySelector('[aria-label=\"Message box\"]')";
      await start(`
        ${kept} = JSON.stringify([{ session: "one", text: "kept text", at: Date.now() }]);
        backend.addSession("one", "Session")`);
      await seen(`${field}.value === "kept text"`, "the draft");
      await seen("document.body.innerText.includes('Your draft is back. It was not sent.')", "the notice");
      await evaluate("backend.device.id = 'another'; backend.dropConnections()");
      await seen(`${field}.value === ""`, "the empty field of the other device");
      assert.equal(await evaluate(`${kept} === undefined`), true, "nothing stays behind");
    });
  });
});
