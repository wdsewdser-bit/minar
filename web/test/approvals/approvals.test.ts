import assert from "node:assert/strict";
import { test } from "node:test";
import { approvalBadge, readApprovalInbox } from "../../src/features/approvals/approvals.ts";
import type { HarnessRpcClient } from "../../src/rpc/client.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { sessionDeps } from "../helpers/controllers.ts";
import { event, s1Event } from "../helpers/events.ts";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes, inRoot, solid } = await mountServer();

const { ApprovalCards } = await load("/src/features/approvals/ApprovalCards.tsx");

const { createPermissionReplies } = await load("/src/features/approvals/createPermissionReplies.ts");

const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");

test("inbox lookup only reads the snapshot and does not confuse missing response with empty", async () => {
  const fetch = (reply: unknown) =>
    ({
      call: async (method, params) => {
        assert.equal(method, "permission.inbox");
        assert.equal(params, undefined);
        return reply;
      },
    }) as Pick<HarnessRpcClient, "call">;
  const empty = { as_of_ms: 100, truncated: false, items: [] };
  const nonempty = {
    ...empty,
    items: [{ session_id: "remote", title: "待审批会话", pending_count: 2, next_expires_at_ms: 200 }],
  };
  assert.deepEqual(await readApprovalInbox(fetch(empty)), empty);
  assert.deepEqual(await readApprovalInbox(fetch(nonempty)), nonempty);
  await assert.rejects(readApprovalInbox(fetch(null)), /The list of approvals has an unknown format/);
  await assert.rejects(
    readApprovalInbox(fetch({ ...empty, items: [null] })),
    /The list of approvals has an unknown format/,
  );
  await assert.rejects(
    readApprovalInbox(fetch({ ...empty, items: [{ ...nonempty.items[0], pending_count: 0 }] })),
    /The list of approvals has an unknown format/,
  );
});

test("badge counts pending decisions, not conversations, and exposes truncated lower bounds", () => {
  const item = (n: number) => ({ pending_count: n, session_id: String(n), title: "", next_expires_at_ms: 200 });
  const snapshot = { items: [item(3), item(5)], truncated: false, as_of_ms: 100 };
  assert.equal(approvalBadge(snapshot), "8");
  assert.equal(approvalBadge({ ...snapshot, truncated: true }), "8+");
  assert.equal(approvalBadge({ ...snapshot, items: [item(120)] }), "99+");
  assert.equal(approvalBadge({ ...snapshot, items: [] }), "");
});

test("the paths of an approval and its answer stay visible, and a repeated request is another one", () => {
  let s = createInitialState();
  s = reduceState(s, {
    type: "event.received",
    event: event(1, "permission.requested", {
      permission_id: "first",
      action: "write",
      resources: ["a.txt"],
      preview: "hello",
    }),
  });
  assert.equal(s.sessions.s.pendingPermissions[0].preview, "hello");
  assert.deepEqual(s.sessions.s.pendingPermissions[0].resources, ["a.txt"]);
  s = reduceState(s, { type: "event.received", event: event(2, "permission.resolved", { permission_id: "first" }) });
  assert.equal(s.sessions.s.pendingPermissions.length, 0);
  s = reduceState(s, {
    type: "event.received",
    event: event(3, "permission.requested", { permission_id: "second", action: "write", resources: ["a.txt"] }),
  });
  assert.equal(s.sessions.s.pendingPermissions[0].permission_id, "second");
});

test("a key that is held down answers one approval", () => {
  const [items, setItems] = solid.createSignal(
    ["p1", "p2", "p3"].map((permission_id) => ({ permission_id, action: "bash", resources: ["git push"] })),
  );
  const replies: string[] = [];
  const { root, dispose } = mountWith(nodes, ApprovalCards, {
    get items() {
      return items();
    },
    submitting: {},
    unsupported: false,
    onReply: (id: string, decision: string) => {
      replies.push(`${id}:${decision}`);
      setItems(items().slice(1));
    },
  });
  const card = root.children[0],
    allow = findAll(root, (node) => node.tag === "button")[0];
  const press = (key: string, repeat: boolean, target: unknown = card) => {
    let prevented = false;
    card.props.onKeyDown({
      key,
      repeat,
      target,
      currentTarget: card,
      isComposing: false,
      preventDefault: () => {
        prevented = true;
      },
      stopPropagation: () => {},
    });
    return prevented;
  };
  press("Enter", false);
  for (let i = 0; i < 5; i++) press("Enter", true);
  assert.deepEqual(replies, ["p1:once"]);
  assert.equal(press("Enter", true, allow), true, "a held Enter on the button does not click it again");
  assert.equal(press("Enter", false, allow), false, "a normal press still clicks the button");
  press("Escape", false);
  for (let i = 0; i < 5; i++) press("Escape", true);
  assert.deepEqual(replies, ["p1:once", "p2:reject"]);
  dispose();
});

test("the narrow rule comes first, and lasting ones need the right to set them", () => {
  const replies: unknown[] = [];
  const card = (item: object, canManage = true) => {
    const mounted = mountWith(nodes, ApprovalCards, {
      items: [{ permission_id: "p1", resources: ["x"], ...item }],
      submitting: {},
      unsupported: false,
      canManage,
      onReply: (...reply: unknown[]) => {
        replies.push(reply);
      },
    });
    const buttons = findAll(mounted.root, (node) => node.tag === "button");
    return { ...mounted, buttons, labels: buttons.map(textOf) };
  };
  const command = { action: "h.bash", suggested_rule: { command_prefix: "cargo test" } };
  const shell = card(command);
  assert.match(textOf(shell.root), /Run a command/);
  assert.ok(!textOf(shell.root).includes("h.bash"), "scripts ask under the same plain name");
  assert.deepEqual(shell.labels, ["Allow once", "Always allow cargo test", "Always allow: Run a command", "Reject"]);
  for (const button of shell.buttons) button.props.onClick();
  assert.deepEqual(replies, [
    ["p1", "once"],
    ["p1", "always", { command_prefix: "cargo test" }],
    ["p1", "always"],
    ["p1", "reject"],
  ]);
  shell.dispose();

  const edit = card({ action: "h.apply_patch", suggested_rule: { directory: "D:\\work\\app\\src" } });
  assert.deepEqual(edit.labels, [
    "Allow once",
    "Always allow changes in …\\src",
    "Always allow: Change a file",
    "Reject",
  ]);
  assert.match(String(edit.buttons[1].props.title), /D:\\work\\app\\src/, "the full folder is one hover away");
  edit.dispose();

  const plain = card({ action: "mcp__files__write" });
  assert.deepEqual(plain.labels, ["Allow once", "Always allow in this session", "Reject"]);
  plain.dispose();
  const viewer = card(command, false);
  assert.deepEqual(viewer.labels, ["Allow once", "Reject"], "the server refuses a lasting rule from this device");
  viewer.dispose();
});

test("a suggested rule goes back unchanged with the answer", async () => {
  const asked = (suggested_rule: unknown) =>
    reduceState(createInitialState(), {
      type: "event.received",
      event: s1Event(1, "permission.requested", {
        permission_id: "p1",
        call_id: "c1",
        action: "bash",
        resources: ["cargo test"],
        suggested_rule,
      }),
    }).sessions.s1.pendingPermissions[0];
  assert.deepEqual(asked({ command_prefix: "cargo test" }).suggested_rule, { command_prefix: "cargo test" });
  for (const nothing of [null, undefined, "cargo test", ["cargo test"]])
    assert.equal(asked(nothing).suggested_rule, undefined);

  await inRoot(async () => {
    const sent: unknown[] = [];
    const { replyPermission } = createPermissionReplies(
      sessionDeps(createSafeRpc, {
        client: {
          mutate: async (method: string, params: object) => {
            sent.push([method, params]);
            return {};
          },
        },
      }),
    );
    await replyPermission("p1", "always", { command_prefix: "cargo test" });
    await replyPermission("p2", "always");
    assert.deepEqual(sent, [
      ["permission.reply", { permission_id: "p1", decision: "always", rule: { command_prefix: "cargo test" } }],
      ["permission.reply", { permission_id: "p2", decision: "always" }],
    ]);
  });
});
