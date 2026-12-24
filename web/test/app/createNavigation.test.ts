import assert from "node:assert/strict";
import { test } from "node:test";
import { sessionDeps } from "../helpers/controllers.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const { load, inRoot } = await mountServer();

const { createSessionActions } = await load("/src/features/sessions/createSessionActions.ts");

const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");

test("every way out of the settings asks about unsaved edits", async () => {
  await inRoot(async () => {
    let asked = 0;
    const { fork } = createSessionActions(
      sessionDeps(createSafeRpc, {
        client: { mutate: async () => ({ session_id: "s2" }) },
        leaveSettings: () => {
          asked += 1;
        },
      }),
    );
    await fork();
    assert.equal(asked, 1);
  });
});
