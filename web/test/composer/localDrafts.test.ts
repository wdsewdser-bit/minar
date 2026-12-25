import assert from "node:assert/strict";
import { test } from "node:test";
import { ComposerDrafts } from "../../src/features/composer/composerDrafts.ts";

function browser() {
  const data = new Map<string, string>();
  const storage = {
    getItem(key: string) {
      return data.get(key) ?? null;
    },
    setItem(key: string, value: string) {
      data.set(key, value);
    },
    removeItem(key: string) {
      data.delete(key);
    },
  } as Storage;
  const errors: string[] = [];
  const tabs: ComposerDrafts[] = [];
  const tab = (epoch = "one", device = "a") => {
    const drafts = new ComposerDrafts();
    drafts.bind(storage, epoch, device, (msg) => errors.push(msg));
    tabs.push(drafts);
    return drafts;
  };
  /** Opens a tab after the others had time to save. */
  const laterTab = (epoch?: string, device?: string) => {
    for (const open of tabs) open.flush();
    return tab(epoch, device);
  };
  return { data, errors, tab, laterTab };
}

test("typing is saved once it pauses, and at the latest when the page goes away", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { tab, data } = browser();
  const a = tab();
  a.enableLocal(true);
  const saved = () => JSON.parse([...data.values()][0]).map((row: { session: string; text: string }) => row.text);
  for (const text of ["h", "he", "hel"]) a.set("s", text);
  assert.deepEqual(saved(), [], "a keystroke does not wait for the storage");
  t.mock.timers.tick(300);
  assert.deepEqual(saved(), ["hel"]);

  a.set("s", "hell");
  a.flush();
  assert.deepEqual(saved(), ["hell"]);

  a.set("s", "hello");
  a.set("s", "");
  t.mock.timers.tick(300);
  assert.deepEqual(saved(), [], "a cleared text is removed although its last version was never saved");
});

test("a text that is still being saved does not come back after it was sent", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { tab } = browser();
  const a = tab();
  a.enableLocal(true);
  a.set("s", "question");
  a.submitting(a.capture("s", []));
  t.mock.timers.tick(1000);
  assert.equal(tab().recoverLocal("s"), false);
});

test("text persistence is opt-in, bound to device + log + session, excluding home and attachments", () => {
  const { tab, laterTab, data } = browser();
  const a = tab();
  a.set("x", "draft");
  a.set(undefined, "home text");
  assert.equal(data.size, 0);
  a.enableLocal(true);
  a.capture("x", ["not-on-disk"]);
  assert.doesNotMatch(JSON.stringify([...data]), /home text|not-on-disk/);
  assert.equal(laterTab("two").recoverLocal("x"), false);
  assert.equal(laterTab("one", "b").recoverLocal("x"), false);
  const other = laterTab();
  assert.equal(other.recoverLocal("y"), false);
  assert.equal(other.recoverLocal("x"), true);
  assert.equal(other.get("x"), "draft");
  other.enableLocal(false);
  a.set("x", "editing in other tab");
  assert.equal(data.size, 0);
  assert.equal(laterTab().recoverLocal("x"), false);
});

test("drafts of a release before 1.0 move to the new name and leave no copy behind", () => {
  const { tab, data } = browser();
  const rows = JSON.stringify([{ session: "s", text: "from the old release", at: Date.now() }]);
  data.set('harness.localDrafts.v1.["one","a"]', rows);
  const drafts = tab();
  assert.equal(drafts.localEnabled(), true);
  assert.equal(drafts.recoverLocal("s"), true);
  assert.equal(drafts.get("s"), "from the old release");
  assert.deepEqual([...data.keys()], ['minar.localDrafts.v1.["one","a"]']);
  drafts.enableLocal(false);
  assert.equal(data.size, 0);
});

test("a pending send is not restored; definitive reject restores; a stale ACK never clears a later edit", () => {
  const { tab, laterTab, data } = browser();
  const a = tab();
  a.enableLocal(true);
  a.set("s", "pending");
  const sent = a.capture("s", []);
  a.submitting(sent);
  assert.equal(laterTab().recoverLocal("s"), false);
  a.notSent(sent);
  assert.equal(laterTab().recoverLocal("s"), true);
  a.submitting(sent);
  const b = laterTab();
  b.set("s", "other edit");
  a.confirm(sent, () => {});
  const restored = laterTab();
  assert.equal(restored.recoverLocal("s"), true);
  assert.equal(restored.get("s"), "other edit");
  b.forget("s");
  assert.equal(laterTab().recoverLocal("s"), false);
  b.set("s", "clear at logout");
  b.clearOwner();
  assert.equal(b.get("s"), "");
  assert.equal(data.size, 0);
});

test("bounded records, expiry, oversized and disabled storage fail without losing current input", () => {
  const { tab, laterTab, data, errors } = browser();
  const a = tab();
  a.enableLocal(true);
  for (let i = 1; i <= 13; i++) a.set(String(i), "text");
  assert.equal(laterTab().recoverLocal("1"), false);
  assert.equal(laterTab().recoverLocal("2"), true);
  a.set("2", "x".repeat(32_001));
  a.flush();
  assert.equal(errors.length, 1);
  assert.equal(a.get("2").length, 32_001);
  assert.equal(laterTab().recoverLocal("2"), false);
  for (const [key, value] of data)
    data.set(key, JSON.stringify(JSON.parse(value).map((r: object) => ({ ...r, at: 1 }))));
  assert.equal(laterTab().recoverLocal("13"), false);
  a.bind(undefined, "one", "a", (m) => errors.push(m));
  a.enableLocal(true);
  assert.equal(a.localEnabled(), false);
  assert.equal(errors.length, 2);
});
