import assert from "node:assert/strict";
import { test } from "node:test";
import { FirstSession } from "../../src/features/composer/firstSession.ts";
import type { HarnessRpcClient } from "../../src/rpc/client.ts";
import { RpcUnconfirmedError } from "../../src/rpc/codec.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { sessionDeps } from "../helpers/controllers.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const { load, inRoot } = await mountServer();

const { RpcError: PageRpcError, RpcUnconfirmedError: PageUnconfirmedError } = await load("/src/rpc/codec.ts");

const { createNewSession } = await load("/src/features/sessions/createNewSession.ts");

const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");

test("a lost answer to the first create repeats the same command, device and workspace", async () => {
  const sent: { method: string; params: unknown; id: string }[] = [];
  const first = new FirstSession();
  let fail = true;
  const client = {
    mutate: async (method: string, params: unknown, { commandId: id }: { commandId: string }) => {
      sent.push({ method, params, id });
      if (fail) throw new RpcUnconfirmedError(method, "lost");
      return { session_id: "new", seq: "1" };
    },
  } as unknown as HarnessRpcClient;
  const p = {
    workspace_id: "a",
    title: "first",
    baseline_tier: "med",
    inherit_auto_selection: true,
    policy_id: "default",
  } as const;
  await assert.rejects(first.create(client, "d", p), /lost/);
  await assert.rejects(first.create(client, "d", { ...p, workspace_id: "b" }), /Choose its working directory again/);
  fail = false;
  assert.deepEqual(await first.create(client, "d", { ...p, title: "changed", baseline_tier: "low" }), {
    sessionId: "new",
    seq: "1",
    title: "first",
  });
  assert.equal(sent.length, 2);
  assert.equal(sent[0].method, "session.create");
  assert.deepEqual(sent[0], sent[1]);
  fail = true;
  await assert.rejects(first.create(client, "d", p), /lost/);
  await assert.rejects(first.create(client, "other", p), /lost/);
  assert.notEqual(sent[1].id, sent[2].id);
  assert.notEqual(sent[2].id, sent[3].id);
});

test("a second click after a lost answer confirms the same session", async () => {
  await inRoot(async () => {
    const calls: Array<{ params: Record<string, unknown>; commandId?: string }> = [];
    let answer: () => unknown = () => {
      throw new PageUnconfirmedError("session.create", "No connection. Waiting for it to come back");
    };
    const state = createInitialState();
    const form = createNewSession(
      sessionDeps(
        createSafeRpc,
        {
          client: {
            mutate: async (_method: string, params: Record<string, unknown>, options?: { commandId?: string }) => {
              calls.push({ params, commandId: options?.commandId });
              return answer();
            },
          },
        },
        state,
      ),
    );
    const submit = () => form.submit({ preventDefault() {} } as Event);
    form.openDialog();
    await submit();
    assert.ok(form.error(), "the dialog explains the lost receipt");
    // The directory caught up meanwhile, so a fresh request would carry another default title.
    state.sessions.s9 = { session_id: "s9" } as never;
    await submit();
    assert.ok(calls[0].commandId);
    assert.deepEqual(calls[1], calls[0]);

    form.setTitle("换个标题");
    await submit();
    assert.notEqual(calls[2].commandId, calls[0].commandId, "an edited form is a new request");
    answer = () => {
      throw new PageRpcError(-32602, "INVALID_PARAMS", "session.create", "INVALID_PARAMS");
    };
    await submit();
    answer = () => ({ session_id: "s2" });
    await submit();
    assert.notEqual(calls[4].commandId, calls[3].commandId, "a definite refusal ends the old request");
    assert.equal(form.dialogOpen(), false);
  });
});
