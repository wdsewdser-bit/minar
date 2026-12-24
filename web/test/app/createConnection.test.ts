import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { stubPage } from "../helpers/mountNodes.ts";
import { reactiveServer } from "../helpers/viteServer.ts";
import { FakeBackend } from "../replay/fakeBackend.ts";

const { load } = await reactiveServer();
const { createRoot } = await load("solid-js");
const { createAppStore } = await load("/src/state/store.ts");
const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");
const { createConnection } = await load("/src/app/createConnection.ts");

const settle = async () => {
  for (let i = 0; i < 200; i++) await Promise.resolve();
};
const workspace = (id: string) => ({ id, root: `/${id}`, name: id });

/** The connection of the page with a real store and a server with one session. `steps` is what it asked the rest of the page for. */
async function connected(t: TestContext) {
  const { window } = stubPage(t, { location: { protocol: "http:", host: "test.invalid" }, fetch });
  const backend = new FakeBackend();
  backend.addSession("first", "First");
  backend.install();
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.mock.property(globalThis, "WebSocket", (window as unknown as typeof globalThis).WebSocket);

  const steps: string[] = [];
  const note = (step: string) => () => void steps.push(step);
  const { state, connection } = createRoot((dispose: () => void) => {
    t.after(dispose);
    const { state, dispatch } = createAppStore();
    const connection = createConnection({
      state,
      dispatch,
      safeRpc: createSafeRpc(dispatch),
      build: { check() {}, forget() {} },
      onNotification() {},
      openDrafts: note("open drafts"),
      later: () => ({
        bootstrap: {
          setTimelineEnabled: (on: boolean) => note(on ? "show timeline" : "hide timeline")(),
          setTimelineFailed() {},
          setCatalogState() {},
          openedArchive: () => null,
          catalogTargets: { onProviders() {}, onTiers() {} },
          loadMachineFeatures: async () => note("read features")(),
        },
        usage: { readUsage: async () => note("read usage")() },
        keepHome: () => false,
      }),
    });
    return { state, connection };
  });
  t.after(() => connection.client.disconnect());
  await connection.connectAndBootstrap();
  return {
    backend,
    connection,
    state,
    steps,
    async pass(ms: number) {
      t.mock.timers.tick(ms);
      await settle();
    },
    lists: () => backend.calls.filter(({ method }) => method === "session.list").map(({ params }) => params),
  };
}

test("the list of sessions is read whole once, then only what changed", async (t) => {
  const { backend, lists, pass, state } = await connected(t);
  assert.deepEqual(lists(), [{ limit: 500 }]);
  assert.deepEqual(Object.keys(state().sessions), ["first"]);
  await pass(5000);
  assert.equal(lists().length, 1, "nothing is newer than the list");

  for (const id of ["second", "third"]) {
    backend.addSession(id, id);
    backend.watermark();
  }
  await pass(1200);
  assert.deepEqual(lists().slice(1), [{ after_gseq: "1", limit: 500 }], "one request for both");
  assert.deepEqual(Object.keys(state().sessions).sort(), ["first", "second", "third"]);
  await pass(5000);
  assert.equal(lists().length, 2);
});

test("an answer that arrives late does not bring back older workspaces", async (t) => {
  const { backend, connection, state } = await connected(t);
  const answers: ((reply: unknown) => void)[] = [];
  backend.replies["session.list"] = () => new Promise((resolve) => answers.push(resolve));
  const both = [connection.refreshSessionDirectory(), connection.refreshSessionDirectory()];
  await settle();
  answers[1]({ items: [], workspaces: [workspace("new")], directory_gseq: "20" });
  await settle();
  answers[0]({ items: [], workspaces: [workspace("old")], directory_gseq: "15" });
  assert.deepEqual(await Promise.all(both), [true, true]);
  assert.deepEqual(
    state().workspaces.map(({ id }: { id: string }) => id),
    ["new"],
  );
});

test("a new connection starts like the first one", async (t) => {
  const { backend, lists, pass, steps, state } = await connected(t);
  const start = ["hide timeline", "open drafts", "read features", "show timeline", "read usage"];
  assert.deepEqual(steps.splice(0), start);

  backend.dropConnections();
  assert.deepEqual(steps.splice(0), ["hide timeline"]);
  await pass(15_000);
  assert.deepEqual(steps, start);
  assert.deepEqual(lists(), [{ limit: 500 }, { limit: 500 }], "the whole list: sessions may be gone");
  assert.deepEqual(state().notices, []);
});
