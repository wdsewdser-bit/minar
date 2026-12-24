import assert from "node:assert/strict";
import { test } from "node:test";
import {
  looksLikeKey,
  providerPayload,
  validateProviderDraft,
  withPastedKey,
} from "../../src/features/providers/providerDraft.ts";
import { button, click, findAll, labelled, mountServer, mountWith, textOf, type } from "../helpers/mountNodes.ts";
import { provider as providerStatus } from "../helpers/provider.ts";

const { load, nodes } = await mountServer();

const { createSignal } = await load("solid-js");

const { ProviderList } = await load("/src/features/providers/ProviderList.tsx");

const { ConfirmHost } = await load("/src/components/ConfirmDialog.tsx");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

const provider = (id: string) => providerStatus({ provider_id: id, base_url: `https://${id}.example/v1` });

test("an edited provider form survives a refresh of the list and its own save", async (t) => {
  const [items, setItems] = createSignal([provider("one"), provider("two")]);
  let saved: (text: string) => void = () => {};
  const { root, dispose } = mountWith(nodes, ProviderList, {
    get items() {
      return items();
    },
    busyId: "",
    canManage: true,
    onSave: () => new Promise<string>((resolve) => (saved = resolve)),
  });
  t.after(dispose);
  click(button(root, "编辑"));
  const url = () => labelled(root, "供应商地址").props.value;
  type(labelled(root, "供应商地址"), "https://new.example/v1");
  setItems([provider("one"), provider("two")]);
  assert.equal(url(), "https://new.example/v1", "after a refresh");

  findAll(root, (node) => node.tag === "form")[0].props.onSubmit({ preventDefault() {} });
  type(labelled(root, "供应商地址"), "https://newer.example/v1");
  saved("已保存");
  await settle();
  assert.equal(url(), "https://newer.example/v1", "text typed during the save");
  assert.match(textOf(root), /已保存/);
});

test("another provider card opens over an edited form only when the user agrees", async (t) => {
  const { root, dispose } = mountWith(nodes, ProviderList, {
    items: [provider("one"), provider("two")],
    busyId: "",
    canManage: true,
  });
  t.after(dispose);
  const question = mountWith(nodes, ConfirmHost, {});
  t.after(question.dispose);
  const open = () => labelled(root, "供应商 ID").props.value;
  click(button(root, "编辑"));
  click(button(root, "编辑"));
  assert.equal(open(), "two", "an untouched form needs no question");
  type(labelled(root, "供应商地址"), "https://new.example/v1");
  click(button(root, "编辑"));
  click(button(question.root, "取消"));
  await settle();
  assert.equal(open(), "two");
  click(button(root, "编辑"));
  click(button(question.root, "放弃并收起"));
  await settle();
  assert.equal(open(), "one");
});

test("a provider in use is deleted on a second yes, and an error leaves with its attempt", async (t) => {
  const inUse = [{ kind: "session", session_id: "s1", title: "Port the parser" }];
  const answers = [
    new Error("PROVIDER_BUSY"),
    { deleted: false, references: inUse },
    { deleted: true, references: inUse },
  ];
  const asked: unknown[][] = [];
  const { root, dispose } = mountWith(nodes, ProviderList, {
    items: [provider("one")],
    busyId: "",
    canManage: true,
    onDelete: async (...args: unknown[]) => {
      const answer = answers[asked.push(args) - 1];
      if (answer instanceof Error) throw answer;
      return answer;
    },
  });
  t.after(dispose);
  const dialog = () => textOf(findAll(root, (node) => node.props.role === "dialog")[0]);
  click(button(root, "删除"));
  click(button(root, "确认删除"));
  await settle();
  assert.match(dialog(), /有回合正在运行/);
  click(button(root, "确认删除"));
  await settle();
  assert.match(dialog(), /仍引用它.*会话「Port the parser」/);
  assert.doesNotMatch(dialog(), /有回合正在运行/);
  click(button(root, "仍然删除"));
  await settle();
  assert.match(dialog(), /供应商已删除.*已失效.*会话「Port the parser」/);
  assert.deepEqual(asked, [
    ["one", false],
    ["one", false],
    ["one", true],
  ]);
});

test("a provider needs a URL, and a variable name instead of a key", () => {
  assert.equal(
    validateProviderDraft({
      id: "my-api",
      url: "https://api.example.com/v1",
      keyEnv: "MY_KEY",
      kind: "chat_completions",
    }),
    null,
  );
  const env = { id: "ds", kind: "anthropic", url: "https://example.test", keyEnv: "sk-fixture" };
  assert.ok(looksLikeKey(env.keyEnv));
  assert.ok(looksLikeKey("a-very-long.key-value"));
  const direct = withPastedKey(env);
  assert.equal(validateProviderDraft(direct), null);
  assert.deepEqual(providerPayload(direct, []), {
    id: "ds",
    kind: "anthropic",
    base_url: env.url,
    api_key_env: "",
    api_key: "sk-fixture",
    models: [],
    custom_models: [],
  });
  const empty = { ...direct, key: "" };
  assert.ok(validateProviderDraft(empty));
  assert.equal(validateProviderDraft({ ...empty, keepKey: true }), null);
  assert.ok(!("api_key" in providerPayload(empty, [])));
  assert.ok(!("api_key" in providerPayload({ ...direct, keyMode: "env", keyEnv: "MY_KEY" }, [])));
  assert.match(validateProviderDraft({ id: "bad id", url: "https://x", keyEnv: "K", kind: "x" })!, /供应商 ID/);
  assert.match(validateProviderDraft({ id: "a", url: "not a url", keyEnv: "K", kind: "x" })!, /URL/);
  assert.match(validateProviderDraft({ id: "a", url: "https://x", keyEnv: "sk-live-123", kind: "x" })!, /变量名/);
});
