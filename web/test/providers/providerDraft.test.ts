import assert from "node:assert/strict";
import { test } from "node:test";
import { button, click, findAll, labelled, mountServer, mountWith, textOf, type } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { ProvidersSection } = await load("/src/features/providers/Providers.tsx");
const { ConfirmHost } = await load("/src/components/ConfirmDialog.tsx");

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

const provider = (id: string) => ({
  provider_id: id,
  kind: "responses",
  base_url: `https://${id}.example/v1`,
  api_key_env: "DEMO_KEY",
  key_set: true,
  available: true,
  models: [],
  models_source: "api",
});

test("an edited provider form survives a refresh of the list and its own save", async (t) => {
  const [items, setItems] = createSignal([provider("one"), provider("two")]);
  let saved: (text: string) => void = () => {};
  const { root, dispose } = mountWith(nodes, ProvidersSection, {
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
  const { root, dispose } = mountWith(nodes, ProvidersSection, {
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
