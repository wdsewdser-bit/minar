import assert from "node:assert/strict";
import { test } from "node:test";
import { inspectorDeps } from "../helpers/controllers.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const { load, inRoot } = await mountServer();

const { createInspectorData } = await load("/src/features/inspector/createInspectorData.ts");

const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");

/** Inspector data with every method advertised; a test overrides only what it observes. */
const inspectorData = (client: unknown, overrides: Record<string, unknown> = {}) =>
  createInspectorData(inspectorDeps(createSafeRpc, { client, ...overrides }));

const settled = () => new Promise((resolve) => setTimeout(resolve, 0));

test("the buttons of a note work while idle and wait only for their own action", async () => {
  await inRoot(async () => {
    let finish = () => {};
    const sent: unknown[] = [];
    const data = inspectorData({
      mutate: (_method: string, params: unknown) => {
        sent.push(params);
        return new Promise<void>((resolve) => {
          finish = resolve;
        });
      },
    });
    assert.equal(data.ledgerNoteActions().disabled, false);
    data.ledgerNoteActions().onUpdateStatus("n1", "done");
    assert.equal(data.ledgerNoteActions().disabled, true);
    finish();
    await settled();
    assert.equal(data.ledgerNoteActions().disabled, false);
    assert.deepEqual(sent, [{ session_id: "s1", action: "upsert", note_id: "n1", status: "done" }]);
    assert.equal(inspectorData({}, { can: () => false }).ledgerNoteActions(), undefined);
  });
});
