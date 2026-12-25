import assert from "node:assert/strict";
import { test } from "node:test";
import { mountServer } from "../helpers/mountNodes.ts";

const { load } = await mountServer();
const { createRoot, createSignal, createEffect } = await load("solid-js");
const { createCan } = await load("/src/rpc/can.ts");

const inRoot = <T>(run: () => T): T =>
  createRoot((dispose: () => void) => {
    try {
      return run();
    } finally {
      dispose();
    }
  });

test("a method counts only when the server announced it, has not refused it, and the device has its scopes", () =>
  inRoot(() => {
    const can = createCan(
      () => ({
        advertisedMethods: ["input.cancel", "permission.inbox"],
        unsupportedMethods: { "permission.inbox": true },
      }),
      () => ["read", "send"],
    );
    assert.equal(can("input.cancel"), true);
    assert.equal(can("input.cancel", "send"), true);
    assert.equal(can("input.cancel", "read", "approve"), false, "one scope is missing");
    assert.equal(can("permission.inbox"), false, "refused");
    assert.equal(can("usage.receipt"), false, "never announced");
  }));

test("a reader hears about a change of the answer only", () => {
  const [offer, setOffer] = createSignal({ advertisedMethods: ["job.list"], unsupportedMethods: {} });
  const seen: boolean[] = [];
  const dispose = createRoot((dispose: () => void) => {
    const can = createCan(offer, () => []);
    createEffect(() => seen.push(can("job.list")));
    return dispose;
  });
  setOffer({ advertisedMethods: ["job.list", "job.cancel"], unsupportedMethods: {} });
  setOffer({ advertisedMethods: ["job.list", "job.cancel"], unsupportedMethods: { "job.list": true } });
  assert.deepEqual(seen, [true, false]);
  dispose();
});
