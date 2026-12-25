import assert from "node:assert/strict";
import { test } from "node:test";
import { inApp, SCENARIO_MS } from "../helpers/browser.ts";

/** Does what a request asks for and tells the pages about it, as the real server does. */
const SERVER = `
  const row = (id) => backend.sessions.find((item) => item.session_id === id);
  Object.assign(backend.replies, {
    "session.create": ({ title }) => (backend.addSession("new", title), { session_id: "new", seq: "1" }),
    "session.update": ({ session_id, patch }) => {
      Object.assign(row(session_id), patch);
      return { seq: backend.emit(session_id, "session.changed", { patch }).seq };
    },
    "session.delete": ({ session_id }) => (backend.sessions.splice(backend.sessions.indexOf(row(session_id)), 1), {}),
    "session.fork": ({ title }) => (backend.addSession("branch", title), { session_id: "branch", title }),
  });`;

test("what a person does with sessions", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, keyboard, tab, seen, start }) => {
    const dialog = "document.querySelector('[role=dialog]')";
    const open = "document.querySelector('.session-row.on')?.dataset.sessionId";
    const listed = "[...document.querySelectorAll('.session-row')].map((row) => row.dataset.sessionId)";
    const named = (scope: string, tag: string, name: string) =>
      `[...(${scope}?.querySelectorAll("${tag}") ?? [])].find((b) => b.textContent.trim() === "${name}")`;
    const press = async (button: string, label: string) => {
      await seen(`((b) => !!b && !b.disabled)(${button})`, label);
      await evaluate(`${button}.focus(); ${button}.click()`);
    };
    /** Opens the menu of a row. */
    const menu = (id: string) =>
      press(`document.querySelector("[data-session-id=${id}] .row-more")`, `the menu of ${id}`);
    const choose = (name: string) => press(named("document", "[role=menuitem]", name), name);
    const answer = (name: string) => press(named(dialog, "button", name), name);
    const write = async (field: string, text: string) => {
      await seen(field, field);
      await evaluate(`${field}.focus(); ${field}.select()`);
      await keyboard.type(text);
    };
    /** What the page asked for, without the id that every command has. */
    const asked = (method: string) =>
      evaluate(`backend.calls.filter((call) => call.method === "${method}")
        .map(({ params: { command, ...request } }) => request)`);
    const says = (text: string) => seen(`document.body.innerText.includes("${text}")`, text);

    await t.test("a new session takes its title from the form and the text from the start page", async () => {
      await tab.resize(1440, 900);
      await start(SERVER);
      const message = "document.querySelector('[aria-label=\"Message box\"]')";
      await write(message, "Look around");
      await press("document.querySelector('.new-session')", "the button for a new session");
      await write(`${dialog}?.querySelector("input[type=text]")`, "Plan");
      await evaluate(`
        create = backend.replies["session.create"];
        backend.replies["session.create"] = () => { throw new Error("WORKSPACE_PATH_INVALID"); }; undefined`);
      await answer("Create");
      await seen(
        `${dialog}?.querySelector("[role=alert]")?.innerText.includes("The working directory does not exist")`,
        "what went wrong",
      );
      await evaluate('backend.replies["session.create"] = create; undefined');
      await answer("Create");
      await seen(`${open} === "new" && !${dialog}`, "the new session");
      const [refused, created] = await asked("session.create");
      assert.deepEqual(created, refused, "the form was kept");
      assert.equal(created.title, "Plan");
      assert.equal(created.workspace_id, "default");
      assert.equal(await evaluate(`${message}.value`), "Look around");
      assert.equal(await evaluate("document.querySelector('.session-row.on .session-title').innerText"), "Plan");
    });

    await t.test("a session gets another title", async () => {
      await start(`${SERVER} backend.addSession("one", "First title")`);
      await menu("one");
      await choose("Rename");
      const field = `${dialog}?.querySelector("input[type=text]")`;
      await seen(`${field}?.value === "First title"`, "the title of now");
      await write(field, " ");
      assert.equal(await evaluate(`${named(dialog, "button", "Save")}.disabled`), true, "a title needs a letter");
      await write(field, "Second title");
      await keyboard.press("Enter");
      await seen(`!${dialog}`, "the closed dialog");
      await seen("document.querySelector('.session-row .session-title').innerText === 'Second title'", "the new title");
      const patch = { title: "Second title" };
      assert.deepEqual(await asked("session.update"), [{ session_id: "one", expected_seq: "1", patch }]);
    });

    await t.test("an archived session makes room for the next one and comes back open", async () => {
      await start(`${SERVER} backend.addSession("one", "Older"); backend.addSession("two", "Newer")`);
      await seen(`${open} === "two"`, "the newer session");
      await menu("two");
      await choose("Archive");
      await seen(`${open} === "one"`, "the next session");
      await says("Archived. The filter “Archived” shows it");
      assert.deepEqual(await evaluate(listed), ["one"]);
      await press("document.querySelector('.archived-toggle')", "the archive");
      await seen(`${listed}.join() === "two"`, "the archived session");
      await menu("two");
      await choose("Take out of the archive");
      await seen(`${open} === "two" && ${listed}.length === 2`, "both sessions, the one from the archive open");
      assert.deepEqual(
        (await asked("session.update")).map((request: { patch: object }) => request.patch),
        [{ archived: true }, { archived: false }],
      );
    });

    await t.test("a session is deleted only after a yes", async () => {
      await start(`${SERVER} backend.addSession("one", "Other"); backend.addSession("two", "Not needed")`);
      await menu("two");
      await choose("Delete…");
      await seen(`${dialog}?.innerText.includes("Not needed")`, "the question names the session");
      await answer("Cancel");
      await seen(`!${dialog}`, "the closed question");
      assert.deepEqual(await asked("session.delete"), []);
      await menu("two");
      await choose("Delete…");
      await answer("Delete permanently");
      await seen(`${open} === "one" && ${listed}.join() === "one"`, "the session that is left");
      assert.deepEqual(await asked("session.delete"), [{ session_id: "two", expected_seq: "1" }]);
      await says("The session was deleted");
    });

    await t.test("a branch opens under a title of its own", async () => {
      await start(`${SERVER} backend.addSession("one", "Session")`);
      await press(named("document", ".top-pill", "Fork"), "the button for a branch");
      await seen(`${open} === "branch"`, "the branch");
      const title = "⑂ Fork: Session (this point)";
      assert.deepEqual(await asked("session.fork"), [{ session_id: "one", title }]);
      await press(named("document", ".top-pill", "Fork"), "the button for a branch of the branch");
      await seen("backend.calls.filter((call) => call.method === 'session.fork').length === 2", "the second request");
      const [, second] = await asked("session.fork");
      assert.equal(second.title, "⑂ Fork: Session (this point) (this point)", "the mark in front is there once");
    });

    await t.test("a running session stays, and a device without the right cannot delete", async () => {
      await start(`
        ${SERVER}
        backend.device.scopes = ["read", "send"];
        backend.addSession("one", "At work");
        backend.emit("one", "run.started", { input_ids: [] }, "r1")`);
      await seen("document.querySelector('.session-row .run-dot')", "the run");
      await menu("one");
      await seen("document.querySelector('[role=menuitem]')", "the menu");
      assert.deepEqual(
        await evaluate(
          "[...document.querySelectorAll('[role=menuitem]')].map((item) => [item.querySelector('span').innerText, item.disabled])",
        ),
        [
          ["Rename", false],
          ["Archive", true],
        ],
      );
    });
  });
});
