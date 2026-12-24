import assert from "node:assert/strict";
import { test } from "node:test";
import { stubPage } from "../helpers/mountNodes.ts";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();
const { createRoot, createSignal } = await load("solid-js");
const { createUsagePolling } = await load("/src/features/usage/createUsagePolling.ts");
const { createAppStore } = await load("/src/state/store.ts");
const createSystemHealth = (deps: any) =>
  createUsagePolling({
    ...createAppStore(),
    running: () => false,
    activeSession: () => null,
    activeEvents: () => [],
    currentTarget: () => ({}),
    ...deps,
  }).systemHealth;

test("the state of the machine is asked for while the server offers it, and forgotten without a connection", async (t) => {
  let dispose = () => {};
  t.after(() => dispose());
  stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
  const wait = async (seconds: number) => {
    t.mock.timers.tick(seconds * 1000);
    await new Promise<void>((resolve) => setImmediate(resolve));
  };
  const [ready, setReady] = createSignal(false);
  const [offered, setOffered] = createSignal(false);
  let calls = 0;
  const client = {
    call: async (method: string) => {
      assert.equal(method, "system.health");
      return { active_turns: ++calls };
    },
  };
  const health = createRoot((disposeRoot: () => void) => {
    dispose = disposeRoot;
    return createSystemHealth({ client, ready, can: () => offered() });
  });
  await wait(60);
  assert.equal(calls, 0);
  setReady(true);
  await wait(60);
  assert.equal(calls, 0, "an older server does not know the method");
  setOffered(true);
  await wait(0);
  assert.equal(health()?.activeTurns, 1);
  await wait(19);
  assert.equal(calls, 1);
  await wait(1);
  assert.equal(health()?.activeTurns, 2);

  setReady(false);
  assert.equal(health(), null);
  await wait(60);
  assert.equal(calls, 2);
});
