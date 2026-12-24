import assert from "node:assert/strict";
import { test } from "node:test";
import { inBrowser, until } from "./browser.ts";

test("the App in a browser", { timeout: 110_000 }, async (t) => {
  await inBrowser(t, "test/replay/app.tsx", async (evaluate, keyboard, tab) => {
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

    for (const previews of [true, false]) {
      await t.test(
        `tool images open in a viewer over the whole page, previews ${previews ? "on" : "off"}`,
        async () => {
          await tab.resize(1440, 900);
          await start(`
          backend.replies["features.get"] = () => ({ features: { enable_chat_image_preview: ${previews} } });
          backend.addSession("one", "Screenshots");
          backend.emit("one", "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "Look" });
          backend.emit("one", "run.started", { input_ids: ["i1"] }, "r1");
          backend.emit("one", "tool.state", {
            call_id: "c1", name: "browser", state: "completed", output: "ok",
            images: [{ url: "/api/sessions/one/attachments/att_tool_" + "a".repeat(64), width: 640, height: 480 }],
          }, "r1");`);
          await seen("document.querySelector('.tool-card')", "the tool card");
          // Without previews the images are part of the opened card.
          if (!previews) await evaluate("document.querySelector('.tool-card summary').click()");
          await seen("document.querySelectorAll('.tool-card .chat-img-thumb').length === 1", "one thumbnail");
          assert.equal(
            await evaluate("!!document.querySelector('.tool-card summary .chat-img-thumb')"),
            previews,
            "a thumbnail in the summary",
          );
          await evaluate("document.querySelector('.chat-img-thumb').focus()");
          // A message slot is the origin of any fixed layer inside it, so the layers have to sit next to the App.
          if (previews) {
            await keyboard.press("Tab", { shift: true });
            await keyboard.press("Tab");
            await seen("document.querySelector('.chat-img-hover')", "the preview of the focused thumbnail");
            assert.equal(await evaluate("!document.querySelector('#root .chat-img-hover')"), true);
          }
          await keyboard.press("Enter");
          await seen("document.activeElement.closest('.chat-lightbox')", "focus moves into the viewer");
          assert.deepEqual(
            await evaluate(`(({ left, top, width, height }) => [left, top, width, height])(
            document.querySelector('.chat-lightbox').getBoundingClientRect())`),
            [0, 0, 1440, 900],
          );
          await keyboard.press("Escape");
          await seen("!document.querySelector('.chat-lightbox')", "Escape closes the viewer");
          await seen("document.activeElement.matches('.chat-img-thumb')", "focus returns to the thumbnail");
        },
      );
    }

    /** Text of the button that has the focus and whether it is the chosen one. */
    const focused = async () => {
      const { text, on } = await evaluate(`(({ innerText, ariaChecked, ariaSelected }) =>
        ({ text: innerText.trim(), on: (ariaChecked ?? ariaSelected) === "true" }))(document.activeElement)`);
      return `${text}${on ? " (on)" : ""}`;
    };

    await t.test("the arrow keys move inside a group of choices", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.replies["provider.list"] = () => ({ items: [{
          provider_id: "demo", kind: "openai", available: true, checked_at_ms: 1, models: ["demo-1"],
          resolved_model_capabilities: { "demo-1": { effort_levels: ["low", "medium", "high"] } },
        }] });
        backend.addSession("one", "First session")`);
      await seen("document.querySelector('.session-row')", "the session list");

      await evaluate("document.querySelector('.search input').focus()");
      await keyboard.press("Tab");
      assert.equal(await focused(), "全部 (on)");
      await keyboard.press("ArrowRight");
      assert.equal(await focused(), "运行 (on)");
      await keyboard.press("End");
      assert.equal(await focused(), "自动 (on)");
      await keyboard.press("ArrowRight");
      assert.equal(await focused(), "全部 (on)", "from the last choice to the first");
      await keyboard.press("Tab");
      assert.equal(await focused(), "按时间 (on)", "Tab leaves the group");

      // A change of the thinking level goes to the server, so passing over a level must not choose it.
      const updates = "backend.calls.filter((call) => call.method === 'session.update').length";
      await evaluate("document.querySelector('.mt-pill').click()");
      await seen(
        "document.querySelector('.mt-panel [aria-label=\"思考强度\"] [aria-checked=true]')",
        "the thinking levels",
      );
      await evaluate("document.querySelector('.mt-panel [aria-label=\"思考强度\"] [aria-checked=true]').focus()");
      const before = await focused();
      await keyboard.press("ArrowRight");
      const next = await focused();
      assert.ok(before.endsWith("(on)") && !next.endsWith("(on)"), `${before} → ${next}`);
      assert.equal(await evaluate(updates), 0);
      await keyboard.press("Enter");
      await seen(`${updates} === 1`, "the chosen level is sent");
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

        await evaluate(`backend.emit("one", "provider.warning", {
          code: "QUOTA_CHILD_NOTICE", state: "told", provider_id: "claude-bridge", child_id: "c1", child_name: "docs",
          window: "five_hour", used_percent: 90.4, reset_at_ms: Date.now() + 3_600_000, message: "told",
        }); undefined`);
        await seen(`${visible}.join().includes("已通知子代理：docs")`, "the subagent that was told");
        assert.equal((await evaluate(visible)).length, 1, "the notice joins the warning of its window");

        await evaluate(`document.querySelector(".banner [aria-label='关闭此提示']").click()`);
        assert.deepEqual(await evaluate(visible), [], "closed by the user");
      });
    }
  });
});
