import assert from "node:assert/strict";
import { test } from "node:test";
import { interruptTurn } from "../../src/rpc/turn.ts";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();

const { createRoot, createSignal } = await load("solid-js");

const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");

const { createRunStop } = await load("/src/features/runs/createRunStop.ts");

test("stopping says what became of the request and is sent once", async (t) => {
  /** Stops a run while the server gives `answer`. Returns what the page says and how often it reads the sessions again. */
  const stop = async (answer: () => Response, runAfterwards = "r1") => {
    const [activeSession, setActiveSession] = createSignal({ session_id: "s1", activeRunId: "r1" });
    const [feedback, setActionFeedback] = createSignal("");
    let refreshed = 0;
    const requests = t.mock.method(globalThis, "fetch", async () => {
      await null;
      setActiveSession({ session_id: "s1", activeRunId: runAfterwards });
      return answer();
    });
    const { stopInFlight, stopping, stopRun } = createRoot(() =>
      createRunStop({
        client: { isConnected: true },
        safeRpc: createSafeRpc(() => {}),
        authSession: () => ({ csrf_token: "csrf" }),
        activeSession,
        refreshSessionDirectory: async () => void refreshed++,
        setActionFeedback,
      }),
    );
    const stopped = stopRun();
    assert.equal(stopping(), true);
    assert.equal(feedback(), "Stopping…");
    await stopRun();
    await stopped;
    assert.equal(stopInFlight(), undefined);
    assert.equal(requests.mock.callCount(), 1);
    requests.mock.restore();
    return [feedback(), refreshed];
  };
  const requested = () => Response.json({ status: "requested" });
  assert.deepEqual(await stop(requested), ["The turn was told to stop and is finishing", 0]);
  assert.deepEqual(await stop(() => Response.json({ status: "already_terminal" })), [
    "The turn has ended, its messages are still loading",
    1,
  ]);
  assert.deepEqual(await stop(() => new Response("no", { status: 403 })), [
    "It is not known whether the turn stopped. Try again",
    0,
  ]);
  assert.deepEqual(await stop(requested, ""), ["The turn has ended", 0]);
});

test("a stop retries a lost answer with the same command, without a socket", async () => {
  const attempts: RequestInit[] = [];
  const submit: typeof fetch = async (url, options) => {
    assert.equal(url, "/api/turn/interrupt");
    attempts.push(options!);
    if (attempts.length === 1) throw new TypeError("response lost");
    return Response.json({ status: "requested" });
  };
  assert.deepEqual(await interruptTurn("session", "run", "csrf", submit), { status: "requested" });
  assert.equal(attempts.length, 2);
  assert.equal(attempts[0].body, attempts[1].body);
  assert.equal(new Headers(attempts[0].headers).get("x-harness-csrf"), "csrf");
  assert.equal(attempts[0].credentials, "same-origin");
  const sent = JSON.parse(String(attempts[0].body));
  assert.deepEqual([sent.session_id, sent.run_id, sent.reason], ["session", "run", "user_stop"]);
  assert.ok(sent.command.id);
});

test("a stop keeps its command id while the server hands over", async () => {
  const seenCommandIds: string[] = [];
  let attempt = 0;
  const fakeFetch = (async (_url: string | URL | Request, init?: RequestInit) => {
    attempt++;
    const body = JSON.parse(String(init?.body ?? "{}")) as { command?: { id?: string } };
    if (body.command?.id) seenCommandIds.push(body.command.id);
    if (attempt < 3) {
      return new Response(JSON.stringify({ code: -32006, message: "hot_deploy_draining" }), { status: 503 });
    }
    return new Response(JSON.stringify({ status: "requested" }), { status: 200 });
  }) as typeof fetch;

  const res = await interruptTurn("s1", "r1", "csrf-tok", fakeFetch);
  assert.equal(res.status, "requested");
  assert.equal(seenCommandIds.length, 3);
  assert.equal(new Set(seenCommandIds).size, 1, "all draining retries must share one command.id");
});
