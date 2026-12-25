import assert from "node:assert/strict";
import { test } from "node:test";
import { inApp, SCENARIO_MS, until } from "../helpers/browser.ts";

test("the App in a browser", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, keyboard, tab, seen, start }) => {
    await t.test("a login that failed while offline is restored when the network is back", async () => {
      // The regular retry, five seconds later, never comes: only the network event can restore the login.
      await start(
        `
        const later = setTimeout;
        window.setTimeout = (run, ms, ...args) => later(run, ms >= 5000 ? 2 ** 31 - 1 : ms, ...args);
        backend.online = false;
        backend.addSession("one", "Kept session")`,
        "document.body.innerText.includes('Not signed in')",
      );
      await evaluate("backend.online = true; dispatchEvent(new Event('online')); undefined");
      await seen("document.body.innerText.includes('Kept session')", "the session list");
      assert.equal(await evaluate("document.body.innerText.includes('Not signed in')"), false);
    });

    await t.test("a click on a desktop notification opens its session", async () => {
      await tab.resize(1440, 900);
      await start(`
        localStorage.setItem("minar.notify", "true");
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

    await t.test("unsaved settings are dropped only after a yes", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.replies["features.set"] = (params) => params;
        backend.addSession("one", "Kept session")`);
      const settings = "document.querySelector('.back-link')";
      const toggle = "document.querySelector('.settings-stack [role=switch]')";
      const answer = (index: number) => `document.querySelectorAll('[role=dialog] .dialog-actions button')[${index}]`;
      await evaluate("document.querySelector('.global-actions .foot-btn').click()");
      await seen("document.querySelector('[data-section=advanced]')", "the settings page");
      await evaluate("document.querySelector('[data-section=advanced]').click()");
      await seen(toggle, "a setting");
      const leaves = () => evaluate("dispatchEvent(new Event('beforeunload', { cancelable: true }))");
      assert.equal(await leaves(), true, "without a draft the browser does not ask");
      const before = await evaluate(`${toggle}.ariaChecked`);
      await evaluate(`${toggle}.click(); ${settings}.click()`);
      await seen(answer(0), "the question");
      await evaluate(`${answer(0)}.click()`);
      await seen("!document.querySelector('[role=dialog]')", "the question is gone");
      assert.equal(await evaluate(`!!${settings}`), true, "a no stays on the page");
      assert.notEqual(await evaluate(`${toggle}.ariaChecked`), before, "with the draft");
      assert.equal(await leaves(), false, "and the browser asks before it closes or reloads the page");
      await evaluate(`${settings}.click()`);
      await seen(answer(1), "the question again");
      await evaluate(`${answer(1)}.click()`);
      await seen("document.querySelector('.session-row')", "the chat after a yes");
    });

    await t.test("the first message opens one session and is sent once", async () => {
      await tab.resize(1440, 900);
      await start(
        `
        window.release = {};
        const answered = (method, answer) => {
          backend.replies[method] = (params) => new Promise((done) => { release[method] = () => done(answer(params)); });
        };
        answered("session.create", ({ title }) => (backend.addSession("first", title), { session_id: "first", seq: "1" }));
        answered("turn.send", () => ({ seq: "2" }))`,
        "document.querySelector('.home')",
      );
      const card = (state: string) => `document.querySelector('.attachment-card.${state}')`;
      const attach = (name: string) =>
        evaluate(`((input, files) => {
          files.items.add(new File(["text"], "${name}", { type: "text/plain" }));
          input.files = files.files;
          input.dispatchEvent(new Event("change", { bubbles: true }));
        })(document.querySelector(".composer input[type=file]"), new DataTransfer())`);
      const field = "document.querySelector('[aria-label=\"Message box\"]')";
      const write = (text: string) =>
        evaluate(`${field}.value = "${text}"; ${field}.dispatchEvent(new Event("input", { bubbles: true }))`);
      const submit = () => evaluate("document.querySelector('form.composer').requestSubmit()");
      const pick = (id: string) => evaluate(`document.querySelector('[data-session-id=${id}] .session-main').click()`);
      const calls = (method: string) => `backend.calls.filter((call) => call.method === "${method}")`;

      await attach("plan.txt");
      await seen(card("is-staged"), "the file waits for its session");
      await write("submitted once");
      await submit();
      await seen("release['session.create']", "the request for a session");
      await submit();
      await evaluate("release['session.create']()");
      await seen("release['turn.send']", "the message is sent");
      assert.equal(
        await evaluate("document.querySelector('.send-btn').disabled"),
        true,
        "the lock moves to the session",
      );
      await submit();

      await write("next message");
      await attach("next.txt");
      await seen(card("is-ready"), "the next file is uploaded");
      await evaluate(`backend.addSession("other", "Other session"); undefined`);
      await seen("document.querySelector('[data-session-id=other]')", "the other session");
      await pick("other");
      await seen(`${field}.value === ""`, "the composer of the other session");
      await write("other draft");
      await evaluate("release['turn.send']()");
      await seen(`!document.querySelector('.send-btn').disabled`, "the other session can send");
      assert.equal(await evaluate(`${field}.value`), "other draft");
      await pick("first");
      await seen(`${field}.value === "next message"`, "the draft written during the sending");
      assert.equal(await evaluate(`!!${card("is-ready")}`), true, "with its file");
      assert.equal(await evaluate(`${calls("session.create")}.length`), 1);
      assert.deepEqual(
        await evaluate(
          `${calls("turn.send")}.map(({ params }) => [params.session_id, params.content, params.attachments])`,
        ),
        [["first", [{ type: "text", text: "submitted once" }], ["first/plan.txt"]]],
      );
    });

    await t.test("text that grows in the chat lays out only the chat", async () => {
      const contain = "getComputedStyle(document.querySelector('.messages-scroll')).contain";
      await tab.resize(1440, 900);
      await start("undefined", "document.querySelector('.home')");
      assert.equal(await evaluate(contain), "none", "the home page takes its height from its content");
      await start('backend.addSession("one", "Session")');
      await seen("!document.querySelector('.home')", "the session");
      assert.equal(await evaluate(contain), "size");
    });

    await t.test("the buttons beside the name fit into the narrow sidebar of a tablet", async () => {
      await tab.resize(1024, 768);
      await start('backend.addSession("one", "Session")');
      assert.deepEqual(
        await evaluate(`[...document.querySelectorAll(".brand button")].map((button) =>
          button.getBoundingClientRect().right <= document.querySelector(".sidebar").getBoundingClientRect().right)`),
        [true, true],
      );
    });

    await t.test("the inspector opens from the bottom bar while the session list closes", async () => {
      await tab.resize(390, 844);
      await start('backend.addSession("one", "Kept session")');
      const item = (name: string) =>
        `[...document.querySelectorAll('.bottom-nav-item')].find((b) => b.innerText.trim() === '${name}')`;
      await seen(item("Sessions"), "the bottom bar");
      await evaluate(`${item("Sessions")}.click()`);
      await seen("document.querySelector('.sheet')", "the session list");
      await evaluate(`${item("Inspector")}.click()`);
      await seen("!document.querySelector('.sheet')", "the list closes");
      // The list steps back in the history a moment later, which must not close the inspector.
      await evaluate("new Promise((done) => setTimeout(done, 300))");
      assert.equal(await evaluate("!!document.querySelector('.wb-inspector.drawer')"), true);
      await evaluate("history.back()");
      await seen("!document.querySelector('.wb-inspector')", "Back closes the inspector");
      assert.equal(await evaluate("!!document.querySelector('.bottom-nav')"), true, "and stays in the App");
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
        backend.replies["provider.list"] = () => ({ items: [backend.provider({
          resolved_model_capabilities: { "demo-1": { effort_levels: ["low", "medium", "high"] } },
        })] });
        backend.addSession("one", "First session")`);
      await seen("document.querySelector('.session-row')", "the session list");

      await evaluate("document.querySelector('.search input').focus()");
      await keyboard.press("Tab");
      assert.equal(await focused(), "All (on)");
      await keyboard.press("ArrowRight");
      assert.equal(await focused(), "Active (on)");
      await keyboard.press("End");
      assert.equal(await focused(), "Automatic (on)");
      await keyboard.press("ArrowRight");
      assert.equal(await focused(), "All (on)", "from the last choice to the first");
      await keyboard.press("Tab");
      assert.equal(await focused(), "By time (on)", "Tab leaves the group");

      // A change of the thinking level goes to the server, so passing over a level must not choose it.
      const updates = "backend.calls.filter((call) => call.method === 'session.update').length";
      await evaluate("document.querySelector('.mt-pill').click()");
      await seen(
        "document.querySelector('.mt-panel [aria-label=\"Thinking effort\"] [aria-checked=true]')",
        "the thinking levels",
      );
      await evaluate(
        "document.querySelector('.mt-panel [aria-label=\"Thinking effort\"] [aria-checked=true]').focus()",
      );
      const before = await focused();
      await keyboard.press("ArrowRight");
      const next = await focused();
      assert.ok(before.endsWith("(on)") && !next.endsWith("(on)"), `${before} → ${next}`);
      assert.equal(await evaluate(updates), 0);
      await keyboard.press("Enter");
      await seen(`${updates} === 1`, "the chosen level is sent");
    });

    await t.test("the focus stays on a tab and returns to the row of a closed child session", async () => {
      await tab.resize(1440, 900);
      await start(`
        backend.replies["session.subagents"] = () => ({ items: [
          { child_id: "child", child_session: true, name: "Scout", state: "completed", brief: "Look around" },
        ] });
        backend.addSession("one", "Parent session");
        backend.emit("child", "message.part", { message_id: "m1", kind: "text", text: "All clear" }, "c1")`);
      const row = "document.querySelector('.subagent-row[data-child=child]')";
      const agentsTab = "document.querySelector('[data-insp-tab=agents]')";
      const openChild = async () => {
        await seen(row, "the child in the list");
        await evaluate(`${row}.focus(); ${row}.click()`);
        await seen("document.querySelector('.child-session-head')", "the child session");
      };
      await evaluate(`${agentsTab}.click()`);
      await openChild();
      await evaluate(`${agentsTab}.focus()`);
      await keyboard.press("ArrowLeft");
      await seen("!document.querySelector('.child-session-head')", "another tab closes the child session");
      await keyboard.press("ArrowRight");
      await seen(row, "the list");
      // The list moves the focus in the next frame.
      await evaluate("new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))");
      assert.equal(await evaluate(`document.activeElement === ${agentsTab}`), true, "the focus stays on the tab");
      await openChild();
      await evaluate("document.querySelector('.agent-all').click()");
      await seen(`${row} && document.activeElement === ${row}`, "the focus is back on the row");
    });

    await t.test("a request for approval shows in the drawer that covers the chat", async () => {
      await tab.resize(390, 844);
      await start('backend.addSession("one", "Waiting session")');
      await seen("document.querySelector('.bottom-nav-item')", "the page");
      await evaluate("document.querySelector('.bottom-nav-item:nth-child(3)').click()");
      await seen("document.querySelector('.wb-inspector.drawer')", "the drawer");
      await evaluate(`
        backend.emit("one", "run.started", { input_ids: [] }, "r1");
        backend.emit("one", "permission.requested", {
          permission_id: "p1", call_id: "c1", action: "bash", resources: ["npm test"],
        }, "r1"); undefined`);
      const notice = "document.querySelector('.insp-approvals button')";
      await seen(`${notice}?.innerText.includes("1 waiting for approval")`, "the notice");
      await evaluate(`${notice}.focus(); ${notice}.click()`);
      await seen("document.activeElement.matches('.approvals')", "the focus is on the request");
      assert.equal(await evaluate("!document.querySelector('.wb-inspector')"), true, "the drawer is closed");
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
            code: "QUOTA_HIGH", provider_id: "claude-bridge", quota_bucket_id: "claude:weekly",
            window: "${window}", used_percent: 90.1, reset_at_ms: Date.now() + ${resetIn}, message: "Subscription: 5-hour quota 90.1% used; the work wraps up now and wakes by itself after the reset.",
          }); undefined`);
        /** Texts of the warnings a user sees now: inside the window and not covered by anything. */
        const visible = `[...document.querySelectorAll(".banner")].filter((banner) => {
            const { left, top, right, bottom } = banner.getBoundingClientRect();
            const inside = left >= 0 && top >= 0 && right <= innerWidth && bottom <= innerHeight;
            return inside && banner.contains(document.elementFromPoint((left + right) / 2, (top + bottom) / 2));
          }).map((banner) => banner.innerText).filter((text) => text.includes("% used"))`;

        await warn("five_hour", 3_600_000);
        await warn("seven_day", 3_600_000);
        const both = await until(async () => {
          const texts = await evaluate(visible);
          return texts.length === 2 && texts;
        }, "both warnings");
        assert.match(both[0], / · 5 hours: 90% used, resets (\w+ \d+ )?\d\d:\d\d/);
        assert.match(both[1], / · 7 days: 90% used/);
        await warn("seven_day", 100);
        await seen(`${visible}.length === 1`, "the end of the window that was reset");
        assert.match((await evaluate(visible))[0], /5 hours/);

        await evaluate(`backend.emit("one", "provider.warning", {
          code: "QUOTA_CHILD_NOTICE", state: "told", provider_id: "claude-bridge", quota_bucket_id: "claude:weekly",
          child_id: "c1", child_name: "docs", message: "told",
          window: "five_hour", used_percent: 90.4, reset_at_ms: Date.now() + 3_600_000,
        }); undefined`);
        await seen(`${visible}.join().includes("Subagents that were told: docs")`, "the subagent that was told");
        assert.equal((await evaluate(visible)).length, 1, "the notice joins the warning of its window");

        await evaluate(`document.querySelector(".banner [aria-label='Close this notice']").click()`);
        assert.deepEqual(await evaluate(visible), [], "closed by the user");
      });
    }
  });
});
