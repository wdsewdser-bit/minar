import assert from "node:assert/strict";
import test from "node:test";
import { ComposerDrafts } from "../../src/features/composer/composerDrafts.ts";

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
