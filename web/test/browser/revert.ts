import assert from "node:assert/strict";
import { test } from "node:test";
import { inApp, SCENARIO_MS } from "../helpers/browser.ts";

test("reverting a conversation", { timeout: SCENARIO_MS }, async (t) => {
  await inApp(t, async ({ evaluate, tab, seen, start }) => {
    const button = (name: string) =>
      `[...document.querySelectorAll("button")].find((b) => [b.textContent.trim(), b.ariaLabel].includes("${name}"))`;
    const enabled = (name: string) => `((b) => !!b && !b.disabled)(${button(name)})`;
    const press = async (name: string) => {
      await seen(enabled(name), name);
      await evaluate(`${button(name)}.click()`);
    };
    const dialog = "document.querySelector('[role=dialog]')";
    const says = (text: string) => seen(`document.body.innerText.includes("${text}")`, text);
    const reverts = () =>
      evaluate(`backend.calls.filter((call) => call.method === "session.revert")
        .map(({ params: { command, ...request } }) => request)`);
    const field = "document.querySelector('[aria-label=消息输入框]')";
    /** One finished turn, a server that plans every revert the same way, and the open dialog. */
    const open = async (prepare = "") => {
      await tab.resize(1440, 900);
      await start(`
        backend.replies["session.revert.preview"] = ({ mode }) => ({
          mode, expected_seq: String(backend.timelines.get("one").length), target_through_seq: "1",
          context_messages_removed: 2, context_messages_restored: 0,
          paths: [], path_count: 0, conflicts: [], conflict_count: 0, fingerprint: "a".repeat(64),
        });
        backend.replies["session.revert"] = () => ({});
        backend.addSession("one", "Session");
        backend.emit("one", "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "Look" });
        backend.emit("one", "run.started", { input_ids: ["i1"] }, "r1");
        backend.emit("one", "run.finished", { reason: "completed" }, "r1");
        ${prepare}`);
      await press("回退到此轮之前");
      await seen(dialog, "the dialog");
    };

    await t.test("what was previewed is what is reverted, and it can be undone", async () => {
      await open();
      assert.equal(await evaluate(enabled("确认回退")), false, "nothing was reviewed yet");
      await press("预览影响");
      await press("确认回退");
      await seen(`!${dialog}`, "the closed dialog");
      const scope = { session_id: "one", expected_seq: "4", mode: "context_only" };
      assert.deepEqual(await reverts(), [{ ...scope, before_message_id: "u1", reviewed_fingerprint: "a".repeat(64) }]);
      await says("回退已完成：仅上下文");
      assert.equal(await evaluate(`${field}.value`), "Look", "the message can be written again");

      await evaluate(`backend.emit("one", "context.activated", { reason: "revert" }, undefined, "op"); undefined`);
      await press("撤销回退");
      await says("已撤销回退");
      assert.deepEqual((await reverts()).at(-1), { ...scope, expected_seq: "5", undo: true });
      assert.equal(await evaluate(`${field}.value`), "", "the text that came back is gone with the revert");
    });

    await t.test("another choice, a refusal and a closed dialog all need a new preview", async () => {
      await open(`backend.replies["session.revert"] = () => { throw new Error("REVISION_CONFLICT"); };`);
      await press("预览影响");
      await seen(enabled("确认回退"), "the reviewed revert");
      await evaluate("document.querySelector('input[value=both]').click()");
      await seen(`!${enabled("确认回退")}`, "a choice that was not reviewed");
      await press("预览影响");
      await press("确认回退");
      await says("回退范围已变化，请重新预览。");
      assert.equal(await evaluate(enabled("确认回退")), false);

      await evaluate(`
        answers = [];
        backend.replies["session.revert.preview"] = () => new Promise((_, refuse) => answers.push(refuse)); undefined`);
      await press("预览影响");
      await seen("answers.length", "the request");
      await press("取消");
      await seen(`!${dialog}`, "the closed dialog");
      await press("回退到此轮之前");
      await evaluate("answers[0](new Error('too late')); new Promise((done) => setTimeout(done, 100))");
      assert.equal(await evaluate(`${dialog}.innerText.includes("too late")`), false);
      assert.equal(await evaluate("document.querySelector('input[value=context_only]').checked"), true);
    });

    await t.test("a device that may not write files reverts only the conversation", async () => {
      await open('backend.device.scopes = ["read", "send"];');
      assert.deepEqual(
        await evaluate("[...document.querySelectorAll('[name=revert-mode]')].map((choice) => choice.disabled)"),
        [false, true, true],
      );
    });
  });
});
