import assert from "node:assert/strict";
import { test } from "node:test";
import { mountServer, stubPage } from "../helpers/mountNodes.ts";

const { load } = await mountServer();
const { createSubagentSync } = await load("/src/features/subagents/createSubagentSync.ts");
const { createRoot, createSignal } = await load("solid-js");

test("the subagent list is read every 5 s while a subagent runs, and the board while its tab is open", async (t) => {
  stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
  const reads: string[] = [];
  let item = { child_id: "c1", state: "running" };
  const [tabOpen, setTabOpen] = createSignal(false);
  const never = () => null;
  const dispose = createRoot((dispose: () => void) => {
    createSubagentSync({
      client: {
        call: async (_method: string, params: { include_team_board?: boolean }) => {
          reads.push(params.include_team_board ? "board" : "list");
          return { items: [item] };
        },
      },
      safeRpc: never,
      state: () => ({ activeSessionId: "s1", connection: {} }),
      ready: () => true,
      activeSession: never,
      activeSessionId: () => "s1",
      activeEvents: () => [],
      activeRunId: () => "r1",
      agentsTabOpen: tabOpen,
    });
    return dispose;
  });
  /** What is read in the next 10 s. */
  const next = async () => {
    reads.length = 0;
    for (let i = 0; i < 10; i++) {
      t.mock.timers.tick(1000);
      await new Promise(setImmediate);
    }
    return reads.join(" ");
  };

  await new Promise(setImmediate);
  assert.equal(await next(), "list list");
  item = { child_id: "c1", state: "completed" };
  assert.equal(await next(), "list", "the last read says that nothing runs any more");
  assert.equal(await next(), "");
  setTabOpen(true);
  assert.deepEqual(reads, ["board"], "at once when the tab opens");
  assert.equal(await next(), "board board");
  dispose();
});
