import assert from "node:assert/strict";
import { test } from "node:test";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();
const { createRoot, createSignal } = await load("solid-js");
const { createSessionChoice } = await load("/src/features/sessions/createSessionChoice.ts");

const target = (provider_id: string) => ({ provider_id, model_id: "m", default_thinking: "off" });

function start(session: object | null = {}, unavailable: string[] = []) {
  const [active, setActive] = createSignal(
    session && { session_id: "s", lastSeq: "9007199254740993", baselineTier: "med", ...session },
  );
  const log: string[] = [];
  let answer: (result: object) => void = () => {};
  const choice = createRoot(() =>
    createSessionChoice({
      state: () => ({
        tiers: [
          { tier: "low", primary: target("p-low"), fallback: null },
          { tier: "med", primary: target("p-med"), fallback: target("p-spare") },
        ],
      }),
      activeSession: active,
      tierReady: () => true,
      providerReady: (id: string) => !unavailable.includes(id),
      providerUnavailable: (id: string) => unavailable.includes(id),
      updateSession: () => {
        log.push("update");
        return new Promise((resolve) => {
          answer = resolve;
        });
      },
      readUsageSoon: () => log.push("usage"),
      setActionFeedback: (message: string) => log.push(message),
    }),
  );
  return { choice, log, setActive, answer: (result: object) => answer(result) };
}

test("a session uses its own model, then the model of its tier", () => {
  assert.equal(start().choice.currentTarget().provider_id, "p-med");
  assert.equal(start({ baselineTier: "low" }).choice.currentTarget().provider_id, "p-low");
  assert.equal(start(null).choice.currentTarget().provider_id, "p-med", "a new session gets the medium tier");
  assert.deepEqual(start({ explicitModel: "p1/vendor/m1", thinking: "high" }).choice.currentTarget(), {
    provider_id: "p1",
    model_id: "vendor/m1",
    default_thinking: "high",
  });
});

test("the spare model of a tier is used while the provider of its first model is unavailable", () => {
  assert.equal(start({}, ["p-med"]).choice.currentTarget().provider_id, "p-spare");
  assert.equal(start({}, ["p-med", "p-spare"]).choice.currentTarget().provider_id, "p-med");
});

test("a model that the server confirmed shows until the event of the change arrives", async () => {
  const { choice, answer, setActive } = start();
  const changed = choice.changeSession({ explicit_model: "p2/m" }, target("p2"));
  assert.equal(choice.currentTarget().provider_id, "p-med");
  answer({ ok: true, value: { seq: "9007199254740995" } });
  await changed;
  assert.equal(choice.currentTarget().provider_id, "p2");
  setActive((session: object) => ({ ...session, lastSeq: "9007199254740994" }));
  assert.equal(choice.currentTarget().provider_id, "p2", "an older event changes nothing");
  setActive((session: object) => ({ ...session, lastSeq: "9007199254740995", explicitModel: "p3/m" }));
  assert.equal(choice.currentTarget().provider_id, "p3");
});

test("one change at a time; the usage is read again only after the server took the change", async () => {
  const { choice, log, answer } = start();
  const first = choice.changeSession({ baseline_tier: "low" });
  assert.equal(choice.updatingSession(), true);
  await choice.changeSession({ baseline_tier: "high" });
  assert.deepEqual(log, ["update"]);
  answer({ ok: true, value: { seq: "9007199254740994" } });
  await first;
  assert.deepEqual(log, ["update", "usage", "The session was updated"]);

  const refused = choice.changeSession({ baseline_tier: "high" });
  answer({ ok: false });
  await refused;
  assert.deepEqual(log, ["update", "usage", "The session was updated", "update"]);
  assert.equal(choice.updatingSession(), false);
});
