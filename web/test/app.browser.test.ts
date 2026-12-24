import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, until } from "./browser.ts";

test("the App in a browser", { timeout: 110_000 }, async (t) => {
  await inBrowser(t, "test/replay/app.tsx", async (evaluate, _keyboard, tab) => {
    const seen = (expression: string, label: string, ms?: number) => until(() => evaluate(expression), label, ms);
    /** Prepares the server, starts the App and waits for its first subscription. Compiling the App takes long. */
    const start = async (
      prepare: string,
      ready = "backend.calls.some((call) => call.method === 'event.subscribe')",
    ) => {
      await tab.reload();
      await evaluate(`${prepare}; void startApp()`);
      await seen(ready, "the App starts", 40_000);
    };

    await t.test("a login that failed while offline is restored when the network is back", async () => {
      await start(
        "backend.online = false; backend.addSession('one', 'Kept session')",
        "document.body.innerText.includes('尚未登录')",
      );
      await evaluate("backend.online = true; dispatchEvent(new Event('online')); undefined");
      // Sooner than the regular retry, which comes after five seconds.
      await seen("document.body.innerText.includes('Kept session')", "the session list", 3000);
      assert.equal(await evaluate("document.body.innerText.includes('尚未登录')"), false);
    });

    await t.test("a click on a desktop notification opens its session", async () => {
      await tab.resize(1440, 900);
      await start(`
        localStorage.setItem("harness.notify", "true");
        window.notifications = [];
        window.Notification = class {
          static permission = "granted";
          constructor() { notifications.push(this); }
          close() {}
        };
        Object.defineProperty(document, "hidden", { value: true });
        backend.addSession("one", "Finished session");
        backend.addSession("two", "Open session")`);
      const open = "document.querySelector('.session-row.on')?.dataset.sessionId";
      await seen(`${open} === "two"`, "the first session");
      await evaluate("document.querySelector('.global-actions .foot-btn').click()");
      await seen("document.querySelector('.back-link')", "the settings page");
      await evaluate(`backend.emit("one", "run.finished", { reason: "completed" }, "r1"); undefined`);
      await seen("notifications.length", "the notification");
      await evaluate("notifications[0].onclick()");
      await seen(`${open} === "one"`, "the session of the notification");
      assert.equal(await evaluate("!document.querySelector('.back-link')"), true, "the settings page is left");
    });

    for (const [width, height] of [
      [1440, 900],
      [390, 844],
    ]) {
      await t.test(`a quota warning is in view while a long turn runs, at ${width} px`, async () => {
        await tab.resize(width, height);
        await start(`
          backend.addSession("one", "Busy session");
          backend.emit("one", "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "Start" });
          backend.emit("one", "run.started", { input_ids: ["i1"], backend: "claude-bridge" }, "r1");
          for (let i = 0; i < 80; i++)
            backend.emit("one", "message.part", { message_id: "a1", kind: "text", text: \`Line \${i}\\n\\n\` }, "r1");`);
        await seen("document.body.innerText.includes('Line 79')", "the running turn");

        const warn = (window: string, resetIn: number) =>
          evaluate(`backend.emit("one", "provider.warning", {
            code: "QUOTA_HIGH", provider_id: "claude-bridge", window: "${window}", used_percent: 90.1,
            reset_at_ms: Date.now() + ${resetIn}, message: "订阅额度提醒：额度已用 90.1%，已安排收尾。",
          }); undefined`);
        /** Texts of the warnings a user sees now: inside the window and not covered by anything. */
        const visible = `[...document.querySelectorAll(".banner")].filter((banner) => {
            const { left, top, right, bottom } = banner.getBoundingClientRect();
            const inside = left >= 0 && top >= 0 && right <= innerWidth && bottom <= innerHeight;
            return inside && banner.contains(document.elementFromPoint((left + right) / 2, (top + bottom) / 2));
          }).map((banner) => banner.innerText).filter((text) => text.includes("额度已用"))`;

        await warn("five_hour", 3_600_000);
        await warn("seven_day", 4000);
        const both = await until(async () => {
          const texts = await evaluate(visible);
          return texts.length === 2 && texts;
        }, "both warnings");
        assert.match(both[0], /5 小时额度已用 90%，\d\d:\d\d 重置/);
        assert.match(both[1], /7 天额度已用 90%/);
        await seen(`${visible}.length === 1`, "the end of the window that was reset");
        assert.match((await evaluate(visible))[0], /5 小时/);

        await evaluate(`document.querySelector(".banner [aria-label='关闭此提示']").click()`);
        assert.deepEqual(await evaluate(visible), [], "closed by the user");
      });
    }
  });
});
