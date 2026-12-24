import assert from "node:assert/strict";
import { test } from "node:test";
import { uploadFile } from "../../src/features/attachments/attachments.ts";
import { RpcError } from "../../src/rpc/codec.ts";
import { drainDelay, HotDrainingError, isDrainingStatus, retryWhileDraining } from "../../src/rpc/hotRetry.ts";
import { interruptTurn } from "../../src/rpc/turn.ts";

test("503 or HOT_DEPLOY_DRAINING body counts as draining", () => {
  assert.equal(isDrainingStatus(503, ""), true);
  assert.equal(isDrainingStatus(500, '{"error":{"message":"HOT_DEPLOY_DRAINING"}}'), true);
  assert.equal(isDrainingStatus(500, '{"error":{"message":"INTERNAL"}}'), false);
});
test("retries draining errors with backoff, then succeeds and clears the waiting flag", async () => {
  let calls = 0;
  const sleeps: number[] = [];
  const waiting: boolean[] = [];
  const r = await retryWhileDraining(
    async () => {
      if (++calls < 4) throw new HotDrainingError();
      return "ok";
    },
    undefined,
    {
      sleep: async (ms) => {
        sleeps.push(ms);
      },
      onWaiting: (w) => waiting.push(w),
    },
  );
  assert.equal(r, "ok");
  assert.deepEqual(sleeps, [1000, 2000, 4000]);
  assert.equal(waiting.at(-1), false);
  assert.equal(waiting[0], true);
  assert.equal(drainDelay(20), 10000);
});
test("gives up after the total budget and never retries other errors", async () => {
  let t = 0;
  let calls = 0;
  await assert.rejects(
    retryWhileDraining(
      async () => {
        calls++;
        throw new HotDrainingError();
      },
      undefined,
      {
        maxMs: 180000,
        now: () => t,
        sleep: async (ms) => {
          t += ms;
        },
      },
    ),
    /HOT_DEPLOY_DRAINING/,
  );
  assert.ok(t <= 180000 && t > 150000, String(t));
  assert.ok(calls > 10);
  let other = 0;
  await assert.rejects(
    retryWhileDraining(
      async () => {
        other++;
        throw new Error("boom");
      },
      undefined,
      { sleep: async () => {} },
    ),
    /boom/,
  );
  assert.equal(other, 1);
  const rpc = new RpcError(-32006, "HOT_DEPLOY_DRAINING", "settings.set");
  let n = 0;
  await retryWhileDraining(
    async () => {
      if (++n < 2) throw rpc;
    },
    undefined,
    { sleep: async () => {} },
  );
  assert.equal(n, 2);
  const busy = new RpcError(-32006, "SESSION_BUSY", "x");
  let m = 0;
  await assert.rejects(
    retryWhileDraining(
      async () => {
        m++;
        throw busy;
      },
      undefined,
      { sleep: async () => {} },
    ),
  );
  assert.equal(m, 1);
});
test("upload retries a 503 draining reply and reports waiting instead of failing", async () => {
  const replies = [
    { status: 503, text: '{"error":{"message":"HOT_DEPLOY_DRAINING"}}' },
    { status: 503, text: "" },
    {
      status: 200,
      text: '{"id":"att_1","session_id":"s","name":"a.txt","blob":{"blake3":"h","bytes":1,"media_type":"text/plain"}}',
    },
  ];
  let opened = 0;
  class FakeXhr {
    status = 0;
    responseText = "";
    upload: any = {};
    withCredentials = false;
    onload: any;
    onerror: any;
    onabort: any;
    open() {
      opened++;
    }
    setRequestHeader() {}
    abort() {
      this.onabort?.();
    }
    send() {
      const r = replies.shift()!;
      queueMicrotask(() => {
        this.status = r.status;
        this.responseText = r.text;
        this.onload();
      });
    }
  }
  (globalThis as any).XMLHttpRequest = FakeXhr;
  const realTimeout = globalThis.setTimeout;
  (globalThis as any).setTimeout = (f: any) => realTimeout(f, 0);
  try {
    const waiting: boolean[] = [];
    const task = uploadFile(
      "s",
      { name: "a.txt", type: "text/plain", size: 1 } as any,
      "csrf",
      () => {},
      (w) => waiting.push(w),
    );
    const up = await task.promise;
    assert.equal(up.id, "att_1");
    assert.equal(opened, 3);
    assert.ok(waiting.includes(true));
    assert.equal(waiting.at(-1), false);
  } finally {
    (globalThis as any).setTimeout = realTimeout;
  }
});
test("stop request retries a 503 instead of failing", async () => {
  let calls = 0;
  const send = (async () => {
    calls++;
    return calls < 3
      ? new Response('{"error":{"message":"HOT_DEPLOY_DRAINING"}}', { status: 503 })
      : new Response('{"status":"requested"}', { status: 200 });
  }) as any;
  const realTimeout = globalThis.setTimeout;
  (globalThis as any).setTimeout = (f: any) => realTimeout(f, 0);
  try {
    assert.deepEqual(await interruptTurn("s", "r", "c", send), { status: "requested" });
    assert.equal(calls, 3);
  } finally {
    (globalThis as any).setTimeout = realTimeout;
  }
});
