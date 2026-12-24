import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import { pasteHandling } from "../src/attachmentsCore.ts";
import { copyMessageText, revertOutcome, towerAutoLoad } from "../src/interactionCore.ts";
import { SESSION_DIRECTORY_LIMIT } from "../src/rpcCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import { childViewLoadFailed, childViewOpening } from "../src/subagentCore.ts";
import type { DurableEvent } from "../src/types.ts";
import { MENU_NAV_ROLES, MENU_NAV_SELECTOR } from "../src/uiCore.ts";

const source = (name: string) => readFileSync(new URL("../src/" + name, import.meta.url), "utf8");

test("W1 账本读失败后不再自动重读，换会话、重连后照常 / a failed ledger read is not retried automatically", () => {
  const conn = {};
  const base = {
    open: true,
    ready: true,
    sessionId: "a",
    loadedSessionId: undefined as string | undefined,
    connection: conn,
  };
  assert.equal(towerAutoLoad(base), true);
  assert.equal(towerAutoLoad({ ...base, failed: { sessionId: "a", connection: conn } }), false);
  assert.equal(towerAutoLoad({ ...base, sessionId: "b", failed: { sessionId: "a", connection: conn } }), true);
  assert.equal(towerAutoLoad({ ...base, connection: {}, failed: { sessionId: "a", connection: conn } }), true);
  assert.equal(towerAutoLoad({ ...base, loadedSessionId: "a" }), false);
  assert.equal(towerAutoLoad({ ...base, open: false }), false);
  assert.equal(towerAutoLoad({ ...base, ready: false }), false);
  assert.equal(towerAutoLoad({ ...base, sessionId: undefined }), false);
});

const ev = (seq: string) =>
  ({ event_id: "e" + seq, seq, type: "message.finalized", data: {} }) as unknown as DurableEvent;

test("W2 子会话补载失败或刷新时保留已显示的内容 / a failed older page keeps what the child view already shows", () => {
  const shown = { id: "c1", parentId: "p", loading: false, events: [ev("8"), ev("9")] };
  const failed = childViewLoadFailed(shown, "c1", "p", "boom");
  assert.deepEqual(failed.events, shown.events);
  assert.equal(failed.error, "boom");
  assert.equal(failed.loading, false);
  const again = childViewOpening(failed, "c1", "p");
  assert.equal(again.loading, false);
  assert.equal(again.loadingMore, true);
  assert.equal(again.error, undefined);
  assert.deepEqual(again.events, shown.events);
  assert.deepEqual(childViewOpening(undefined, "c1", "p"), { id: "c1", parentId: "p", loading: true, events: [] });
  assert.deepEqual(childViewOpening(shown, "c2", "p"), { id: "c2", parentId: "p", loading: true, events: [] });
  assert.deepEqual(childViewLoadFailed(undefined, "c1", "p", "boom"), {
    id: "c1",
    parentId: "p",
    loading: false,
    events: [],
    error: "boom",
  });
  assert.deepEqual(childViewLoadFailed(shown, "c2", "p", "boom").events, []);
});

test("W3 粘贴文本、文件、两者混合 / paste keeps the text when files come with it", () => {
  assert.deepEqual(pasteHandling(0, "hi"), { attach: false, keepDefault: true });
  assert.deepEqual(pasteHandling(1, ""), { attach: true, keepDefault: false });
  assert.deepEqual(pasteHandling(2, "caption"), { attach: true, keepDefault: true });
  assert.match(source("Composer.tsx"), /pasteHandling\(/);
});

test("W6 目录一次取满 500 条，全量刷新也一样 / the directory asks for the full page everywhere", () => {
  assert.equal(SESSION_DIRECTORY_LIMIT, 500);
  const app = source("App.tsx");
  const call = app.slice(app.indexOf('"session.list"'), app.indexOf('"session.list"') + 220);
  assert.equal((call.match(/limit: SESSION_DIRECTORY_LIMIT/g) || []).length, 2, call);
});

test("R1 回退有冲突或中途出错时不报完成 / a revert with conflicts is not reported as done", () => {
  const ctx = revertOutcome("context_only", { file_report: null, rejection: null });
  assert.deepEqual([ctx.complete, ctx.contextReverted], [true, true]);
  assert.equal(ctx.message, "回退已完成：仅上下文");
  const files = revertOutcome("files_only", {
    file_report: { restored_paths: ["a", "b"], conflicts: [], unrestored_paths: [], all_restored: true },
  });
  assert.deepEqual([files.complete, files.contextReverted], [true, false]);
  assert.match(files.message, /^回退已完成：仅文件，已恢复 2 个文件/);
  const report = {
    restored_paths: ["a"],
    conflicts: [{ path_display: "src/x.ts" }],
    unrestored_paths: [],
    all_restored: false,
  };
  const conflict = revertOutcome("both", { file_report: report, rejection: { message: "refused" } });
  assert.deepEqual([conflict.complete, conflict.contextReverted], [false, true]);
  assert(!conflict.message.includes("回退已完成"));
  assert.match(conflict.message, /1 个文件.*src\/x\.ts.*已恢复 1 个文件.*对话上下文已回退/);
  assert.deepEqual(revertOutcome("files_only", { file_report: report }).contextReverted, false);
  const io = revertOutcome("both", {
    file_report: {
      restored_paths: ["a"],
      conflicts: [],
      unrestored_paths: ["b", "c"],
      partial_io_error: "disk full",
      all_restored: false,
    },
  });
  assert.deepEqual([io.complete, io.contextReverted], [false, false]);
  assert.match(io.message, /disk full.*已恢复 1 个文件，2 个未处理.*对话上下文未回退/);
  assert.equal(revertOutcome("both", undefined).complete, true);
  assert.equal(revertOutcome("both", { rejection: { message: "no" } }).complete, false);
});

test("R4 复制延迟加载的消息先取全文 / copying a deferred message loads the full text first", async () => {
  let deferred = true,
    text = "preview";
  const written: string[] = [];
  const run = (loadOk: boolean, writeOk: boolean) =>
    copyMessageText({
      deferred: () => deferred,
      text: () => text,
      loadFull: async () => {
        if (loadOk) {
          deferred = false;
          text = "full text";
        }
      },
      write: async (t) => {
        written.push(t);
        return writeOk;
      },
    });
  assert.match(await run(false, true), /没有读到/);
  assert.deepEqual(written, []);
  assert.match(await run(true, false), /再点一次/);
  assert.deepEqual(written, ["full text"]);
  assert.equal(await run(true, true), "已复制到剪贴板");
  deferred = true;
  text = "preview";
  assert.equal(await run(true, true), "已复制完整正文到剪贴板");
  assert.equal(written.at(-1), "full text");
  deferred = false;
  assert.match(await run(true, false), /^复制失败/);
});

test("R5 菜单方向键覆盖界面里用到的每种菜单项 / arrow keys reach every menu item role in use", () => {
  assert(MENU_NAV_SELECTOR.includes("[role=menuitemradio]:not([disabled])"));
  const used = new Set<string>();
  for (const name of readdirSync(new URL("../src/", import.meta.url))) {
    if (!name.endsWith(".tsx")) continue;
    for (const m of source(name).matchAll(/role="(menuitem\w*|option)"/g)) used.add(m[1]);
  }
  assert(used.has("menuitemradio") && used.has("menuitem") && used.has("option"), [...used].join());
  for (const role of used) assert((MENU_NAV_ROLES as readonly string[]).includes(role), role);
  assert.match(source("ui.tsx"), /querySelectorAll<HTMLElement>\(MENU_NAV_SELECTOR\)/);
});

test("相同的提示只显示一条 / an identical notice is shown once", () => {
  let state = createInitialState();
  for (let i = 0; i < 20; i++) state = reduceState(state, { type: "notice.push", message: "WebSocket closed" });
  state = reduceState(state, { type: "notice.push", message: "other" });
  assert.deepEqual(state.notices, ["WebSocket closed", "other"]);
  state = reduceState(state, { type: "notice.clear", index: 0 });
  state = reduceState(state, { type: "notice.push", message: "WebSocket closed" });
  assert.deepEqual(state.notices, ["other", "WebSocket closed"]);
});
