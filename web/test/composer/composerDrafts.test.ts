import assert from "node:assert/strict";
import { test } from "node:test";
import { ComposerDrafts } from "../../src/features/composer/composerDrafts.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";

test("restoring explicitly withdrawn input fills only an empty draft in the intended session", () => {
  const drafts = new ComposerDrafts();
  drafts.set("first", "new draft");
  drafts.set("other", "other session");
  assert.equal(drafts.restoreEmpty("first", "withdrawn text"), false);
  assert.equal(drafts.get("first"), "new draft");
  drafts.set("first", "");
  assert.equal(drafts.restoreEmpty("first", "withdrawn text"), true);
  assert.equal(drafts.get("first"), "withdrawn text");
  assert.equal(drafts.get("other"), "other session");
  drafts.set("first", " ");
  assert.equal(drafts.restoreEmpty("first", "never replace whitespace either"), false);
});

test("a text without a session survives a refresh until a session is chosen", () => {
  let s = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [{ session_id: "other" }],
    keepHome: true,
  });
  assert.equal(s.activeSessionId, null);
  s = reduceState(s, {
    type: "baseline.commit",
    baseline: { subscriptionKey: "k", cutGseq: "4", timeline: [], liveBlocks: [] },
    logEpoch: "x",
    keepHome: true,
  });
  assert.equal(s.activeSessionId, null);
  const event = {
    stream_id: "other",
    seq: "2",
    gseq: "5",
    type: "session.created",
    data: { title: "other" },
  } as DurableEvent;
  s = reduceState(s, { type: "event.received", event, keepHome: true });
  assert.equal(s.activeSessionId, null);
  assert.equal(s.sessions.other.title, "other");
  s = reduceState(s, { type: "session.select", sessionId: "new" });
  assert.equal(s.activeSessionId, "new");
});

test("text that a reload would lose is reported, stored text is not", () => {
  const rows = new Map<string, string>();
  const storage = {
    getItem: (key: string) => rows.get(key) ?? null,
    setItem: (key: string, value: string) => void rows.set(key, value),
    removeItem: (key: string) => void rows.delete(key),
  };
  const drafts = new ComposerDrafts();
  drafts.bind(storage as unknown as Storage, "epoch", "dev", () => {});
  assert.equal(drafts.unsaved(), false);
  drafts.set("s1", " \n");
  assert.equal(drafts.unsaved(), false, "blank text is not worth a prompt");
  drafts.set("s1", "没发出的长文字");
  assert.equal(drafts.unsaved(), true);
  drafts.enableLocal(true);
  assert.equal(drafts.unsaved(), false);
  drafts.set(undefined, "首页还没归到会话的文字");
  assert.equal(drafts.unsaved(), true, "home text has no session to be stored under");
  drafts.set(undefined, "");
  drafts.set("s1", "长".repeat(32_001));
  assert.equal(drafts.unsaved(), true, "over the local limit nothing is stored");
});
