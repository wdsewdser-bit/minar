import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import {
  button,
  click,
  findAll,
  labelled,
  mountServer,
  mountWith,
  stubPage,
  textOf,
  type,
} from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createFieldDrafts } = await load("/src/lib/fieldDrafts.ts");
const { authorizationUrl } = await load("/src/features/providers/AccountPool.tsx");

const cooling = Date.UTC(2030, 0, 2, 3, 4);
const accounts = [
  {
    key: "a",
    slot: "slot-a",
    email: "first@example.com",
    active: true,
    cooldown_until: null,
    cooldown_estimated: false,
    quota: { windows: [{ limit_id: "codex", window_minutes: 300, used_percent: 28, reset_at_ms: null }] },
  },
  {
    key: "b",
    slot: "slot-b",
    email: "second@example.com",
    active: false,
    needs_login: true,
    cooldown_until: cooling,
    cooldown_estimated: true,
    quota: { windows: [] },
  },
];
const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

const channels = [
  {
    channel: "agy",
    name: "AGY",
    component: (await load("/src/features/providers/AgyLogin.tsx")).AgyLogin,
    url: "https://accounts.google.com/o/oauth2/auth",
  },
  {
    channel: "chatgpt",
    name: "ChatGPT",
    component: (await load("/src/features/providers/ChatGptLogin.tsx")).ChatGptLogin,
    url: "https://auth.openai.com/codex/device",
  },
];
type Channel = (typeof channels)[number];

/** Mounts the card of a channel against a server with two accounts. `answers` replaces the answers of single methods. */
async function pool(
  t: TestContext,
  { channel, component }: Channel,
  answers: Record<string, (params: any) => unknown> = {},
) {
  let dispose = () => {};
  t.after(() => dispose());
  const opened: string[] = [];
  stubPage(t, { open: (url: string) => opened.push(url) });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const calls: [string, unknown][] = [];
  const server = {
    status: { accounts, auto_rotate: true, login_state: "idle", logged_in: true } as object,
    changes: 0,
  };
  const action = async (method: string, params?: unknown) => {
    const name = method.replace(`${channel}.`, "");
    calls.push([name, params]);
    if (answers[name]) return answers[name](params);
    return name === "status" ? server.status : {};
  };
  const fields = createFieldDrafts();
  const mounted = mountWith(nodes, component, {
    action,
    fields,
    canManage: true,
    saving: false,
    onChanged: async () => server.changes++,
  });
  const { root } = mounted;
  dispose = mounted.dispose;
  await settle();
  return {
    root,
    calls,
    fields,
    server,
    opened,
    press: async (text: string) => {
      click(button(root, text));
      await settle();
    },
  };
}

for (const channel of channels) {
  test(`${channel.name}: the accounts stay on the page while another login starts`, async (t) => {
    const { root, press, calls } = await pool(t, channel, {
      add: () => ({ login_state: "pending_browser", authorization_url: channel.url }),
    });
    assert.match(textOf(root), /first@example.com/);
    await press("Add an account with the browser");
    assert.ok(calls.some(([name]) => name === "add"));
    assert.match(textOf(root), /first@example.com/);
  });

  test(`${channel.name}: automatic rotation is saved with the save bar`, async (t) => {
    const { root, calls, fields } = await pool(t, channel);
    const rotate = findAll(root, (node) => node.props.type === "checkbox")[0];
    rotate.props.onChange({ currentTarget: { checked: false } });
    await settle();
    assert.deepEqual(
      calls.filter(([name]) => name !== "status"),
      [],
    );
    assert.deepEqual(
      fields.saveItems().map((item: { label: string }) => item.label),
      [`Automatic rotation of ${channel.name}`],
    );
    await fields.saveItems()[0].run();
    assert.deepEqual(calls.at(-1), ["set_auto_rotate", { enabled: false }]);
  });
}

for (const channel of channels) {
  test(`${channel.name}: switching asks for the accounts again and reports the change`, async (t) => {
    const { root, press, calls, server } = await pool(t, channel, { switch: () => ({ accounts: [] }) });
    const buttons = findAll(root, (node) => textOf(node) === "Use this account" && node.tag === "button");
    assert.deepEqual(
      buttons.map((node) => node.props.disabled),
      [true, false],
      "the account in use needs no switch",
    );
    assert.match(
      textOf(root),
      /This account needs a new login\. Until then the rotation leaves it out\..*Paused until .* \(local estimate\)/,
    );
    server.status = {
      ...server.status,
      accounts: [
        { ...accounts[0], active: false },
        { ...accounts[1], active: true },
      ],
    };
    click(buttons[1]);
    await settle();
    assert.deepEqual(calls.slice(1), [
      ["switch", { key: "b" }],
      ["status", undefined],
    ]);
    assert.match(textOf(root), /second@example.com · in use/);
    assert.equal(server.changes, 1);
    await press("Refresh");
    assert.equal(server.changes, 1, "an unchanged list is not a change");
    const [kept] = findAll(root, (node) => textOf(node) === "Use this account" && node.tag === "button");
    assert.equal(kept, buttons[0], "the rows keep their buttons, and with them the keyboard focus");
  });

  test(`${channel.name}: a refused action says why and keeps the list`, async (t) => {
    const { root } = await pool(t, channel, { switch: () => Promise.reject(new Error("CHANNEL_BUSY")) });
    click(findAll(root, (node) => textOf(node) === "Use this account" && node.tag === "button")[1]);
    await settle();
    assert.match(textOf(findAll(root, (node) => node.props.role === "alert")[0]), /CHANNEL_BUSY/);
    assert.match(textOf(root), /first@example.com.*second@example.com/);
  });
}

test("only the real login page of a channel is opened", async (t) => {
  for (const { url } of channels) {
    const { origin } = new URL(url);
    assert.equal(authorizationUrl(url, origin), url);
    for (const bad of [
      "javascript:alert(1)",
      url.replace("https:", "http:"),
      "https://evil.test/",
      url.replace("//", "//user:secret@"),
      undefined,
    ])
      assert.throws(() => authorizationUrl(bad, origin));
  }
  const { root, press, opened } = await pool(t, channels[1], {
    add: () => ({ verification_url: "https://evil.test/" }),
  });
  await press("Add an account with a device code");
  assert.deepEqual(opened, []);
  assert.match(textOf(root), /The address for the login is not valid/);
});

test("AGY: the plan and the pasted code finish a login", async (t) => {
  const { root, press, calls, server } = await pool(t, channels[0]);
  server.status = { ...server.status, login_state: "pending_plan", plan_options: ["Personal", "Team"] };
  await press("Add an account with a code (remote)");
  await press("Team");
  assert.deepEqual(calls.at(-2), ["submit_code", { code: "2" }]);
  assert.match(textOf(root), /Plan chosen, finishing the login…/);

  server.status = { ...server.status, login_state: "pending_manual", authorization_url: channels[0].url };
  await press("Refresh");
  assert.equal(findAll(root, (node) => node.tag === "a")[0].props.href, channels[0].url);
  const field = labelled(root, "Code or callback URL");
  assert.equal(button(root, "Submit the code").props.disabled, true);
  type(field, " 4/abc ");
  assert.equal(button(root, "Submit the code").props.disabled, false);
  findAll(root, (node) => node.tag === "form")[0].props.onSubmit({ preventDefault() {} });
  await settle();
  assert.deepEqual(calls.at(-2), ["submit_code", { code: "4/abc" }]);

  server.status = { ...server.status, login_state: "complete", authorization_url: null };
  t.mock.timers.tick(2000);
  await settle();
  assert.match(
    textOf(root),
    /The AGY account was added, in a folder of its own\./,
    "the new state replaces the text of the last action",
  );
  assert.equal(labelled(root, "Code or callback URL"), undefined);
});

test("AGY: credential files are imported one by one, and a bad file does not stop the others", async (t) => {
  const { root, calls } = await pool(t, channels[0], {
    import: ({ json }) => (json === "bad" ? Promise.reject(new Error("凭证无效")) : {}),
  });
  const file = (name: string, text: string) => ({ name, text: async () => text });
  const choose = async (files: object[]) => {
    findAll(root, (node) => node.props.type === "file")[0].props.onChange({ currentTarget: { files } });
    await settle();
  };
  await choose([file("one.json", "bad"), file("two.json", "good")]);
  assert.equal(calls.filter(([name]) => name === "import").length, 2);
  assert.match(textOf(root), /1 account was imported, some failed: one.json: 凭证无效/);
  await choose([file("one.json", "bad")]);
  assert.match(
    textOf(findAll(root, (node) => node.props.role === "alert")[0]),
    /The import failed: one.json: 凭证无效/,
  );
});

test("AGY: the code field is empty again for the next login", async (t) => {
  const { root, press, server } = await pool(t, channels[0]);
  const waiting = { accounts, auto_rotate: true, login_state: "pending_manual" };
  server.status = waiting;
  await press("Add an account with a code (remote)");
  type(labelled(root, "Code or callback URL"), "4/first");
  server.status = { ...waiting, login_state: "complete" };
  await press("Refresh");
  assert.equal(labelled(root, "Code or callback URL"), undefined);
  server.status = waiting;
  await press("Add an account with a code (remote)");
  assert.equal(labelled(root, "Code or callback URL").props.value, "");
});

test("AGY: pasted credentials survive folding the field, and go once they are imported", async (t) => {
  let broken = true;
  const { root, press, calls } = await pool(t, channels[0], {
    import: () => {
      if (broken) throw new Error("credentials expired");
      return {};
    },
  });
  await press("Paste JSON");
  type(labelled(root, "Credentials (JSON)"), ' {"refresh_token":"r"} ');
  await press("Hide the field");
  await press("Paste JSON");
  await press("Check and import");
  assert.match(textOf(root), /credentials expired/);
  assert.equal(
    labelled(root, "Credentials (JSON)").props.value,
    ' {"refresh_token":"r"} ',
    "a failed import can be repeated",
  );
  broken = false;
  await press("Check and import");
  assert.deepEqual(calls.filter(([name]) => name === "import").at(-1), ["import", { json: '{"refresh_token":"r"}' }]);
  assert.equal(labelled(root, "Credentials (JSON)"), undefined);
  await press("Paste JSON");
  assert.equal(labelled(root, "Credentials (JSON)").props.value, "");
});
