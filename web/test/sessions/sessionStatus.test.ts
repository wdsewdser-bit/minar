import assert from "node:assert/strict";
import test from "node:test";
import { permissionReplyFeedback } from "../../src/features/approvals/approvals.ts";
import { SessionRevisions } from "../../src/state/revisions.ts";

test("accepted setting revision precedes subscription replay without a false CAS conflict", () => {
  const r = new SessionRevisions();
  assert.equal(r.next("a", "1"), "1");
  r.acknowledge("a", "2");
  assert.equal(r.next("a", "1"), "2");
  r.acknowledge("a", "3");
  assert.equal(r.next("a", "2"), "3");
  assert.equal(r.next("a", "9007199254740993"), "9007199254740993");
  assert.equal(r.next("b", "1"), "1");
});
test("reject feedback never claims approval", () => {
  assert.match(permissionReplyFeedback("reject"), /rejection/);
  assert(!permissionReplyFeedback("reject").includes("Needs your approval"));
  assert.match(
    permissionReplyFeedback("once"),
    /Your approval was sent\. If the request comes again, check its new ID and the content of the file/,
  );
});
