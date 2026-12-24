import assert from "node:assert/strict";
import { test } from "node:test";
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
    assert.equal(feedback(), "正在停止…");
    await stopRun();
    await stopped;
    assert.equal(stopInFlight(), undefined);
    assert.equal(requests.mock.callCount(), 1);
    requests.mock.restore();
    return [feedback(), refreshed];
  };
  const requested = () => Response.json({ status: "requested" });
  assert.deepEqual(await stop(requested), ["已发送停止请求，正在收尾", 0]);
  assert.deepEqual(await stop(() => Response.json({ status: "already_terminal" })), ["回合已结束，等待同步", 1]);
  assert.deepEqual(await stop(() => new Response("no", { status: 403 })), ["未能确认停止，请重试", 0]);
  assert.deepEqual(await stop(requested, ""), ["回合已结束", 0]);
});
