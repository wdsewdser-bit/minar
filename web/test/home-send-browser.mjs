import assert from "node:assert/strict";

// Installed before the real App loads. Release the three replies independently to test the races.
function installHomeSendRpc() {
  const device = { id: "fixture-device", scopes: ["read", "write", "manage"] };
  const sessions = [];
  const rpc = {
    creates: 0,
    sends: [],
    listeners: {},
    finish(method) {
      const reply = this.listeners[method];
      if (!reply) throw new Error("No pending " + method);
      delete this.listeners[method];
      reply();
    },
  };
  window.homeSendRpc = rpc;
  const fetch = window.fetch.bind(window);
  window.fetch = (url, options) =>
    url === "/auth/session"
      ? Promise.resolve(Response.json({ device_id: device.id, scopes: device.scopes, csrf_token: "fixture" }))
      : fetch(url, options);
  window.WebSocket = class extends EventTarget {
    readyState = 0;
    constructor() {
      super();
      queueMicrotask(() => {
        this.readyState = 1;
        this.dispatchEvent(new Event("open"));
      });
    }
    close() {
      this.readyState = 3;
      this.dispatchEvent(new CloseEvent("close"));
    }
    send(raw) {
      const { id, method, params } = JSON.parse(raw);
      const emit = (msg) => this.dispatchEvent(new MessageEvent("message", { data: JSON.stringify(msg) }));
      const reply = (result) => emit({ id, result });
      const notify = (method, params) => emit({ method, params });
      queueMicrotask(() => {
        if (method === "initialize") {
          reply({ server_instance_id: "fixture", log_epoch: "fixture", device, capabilities: { methods: [] } });
        } else if (method === "session.list") {
          const directory = () => reply({ items: sessions, directory_gseq: String(sessions.length) });
          if (sessions.length && !rpc.directoryDone)
            rpc.listeners.directory = () => {
              rpc.directoryDone = true;
              directory();
            };
          else directory();
        } else if (method === "event.subscribe") {
          const sid = params.session_ids[0],
            row = sessions.find((item) => item.session_id === sid);
          const subscription_key = sid ?? "global",
            cut_gseq = String(sessions.length);
          const timeline = row
            ? [
                {
                  event_id: sid,
                  stream_id: sid,
                  type: "session.created",
                  seq: "1",
                  gseq: row.last_event_gseq,
                  at_ms: 1,
                  data: row,
                },
              ]
            : [];
          reply({ subscription_key, mode: params.mode, cut_gseq });
          notify("subscription.snapshot", {
            subscription_key,
            cut_gseq,
            chunk_index: "0",
            complete: true,
            timeline,
            live_blocks: [],
          });
          notify("subscription.synced", { subscription_key, gseq: cut_gseq });
          rpc.subscribed = true;
        } else if (method === "session.create") {
          rpc.creates++;
          rpc.listeners.create = () => {
            sessions.push(
              { session_id: "first", title: params.title, seq: "1", last_event_gseq: "1" },
              { session_id: "other", title: "其他会话", seq: "1", last_event_gseq: "2" },
            );
            reply({ session_id: "first", seq: "1" });
          };
        } else if (method === "turn.send") {
          rpc.sends.push(params);
          rpc.listeners.turn = () => reply({ seq: "2" });
        } else if (method === "features.get") reply({ features: {} });
        else if (method === "provider.list")
          reply({ items: [{ provider_id: "fixture", available: true, checked_at_ms: 1 }] });
        else if (method === "tier.list")
          reply({
            tiers: [{ tier: "med", primary: { provider_id: "fixture", model_id: "fixture", default_thinking: "off" } }],
            available_models: [],
          });
        else reply({ items: [] });
      });
    }
  };
  window.XMLHttpRequest = class {
    upload = {};
    open(_method, url) {
      this.url = url;
    }
    setRequestHeader() {}
    send(file) {
      const sid = this.url.split("/")[3];
      this.status = 200;
      this.responseText = JSON.stringify({
        id: sid + "-attachment",
        session_id: sid,
        name: file.name,
        blob: { blake3: "fixture", bytes: file.size, media_type: file.type },
      });
      queueMicrotask(() => this.onload());
    }
    abort() {
      this.onabort?.();
    }
  };
}

export async function verifyHomeSend({ cdp, js, until, fill, value, url, shot = async () => {} }) {
  await cdp("Page.enable");
  const { identifier } = await cdp("Page.addScriptToEvaluateOnNewDocument", {
    source: "(" + installHomeSendRpc + ")()",
  });
  const input = "消息输入框";
  const send = 'document.querySelector(".send-btn")';
  const submitAgain = () => js('document.querySelector("form.composer").requestSubmit()');
  const sends = () => js("homeSendRpc.sends.map(p => [p.session_id, p.expected_seq, p.content, p.attachments ?? []])");
  async function pickSession(id, mobile) {
    if (mobile) await js("document.querySelector('.topbar button[aria-label=\"会话列表\"]').click()");
    const row =
      "document.querySelector(" +
      JSON.stringify((mobile ? '[role="dialog"] ' : "aside ") + '[data-session-id="' + id + '"] .session-main') +
      ")";
    await until(() => js("!!" + row));
    await js(row + ".click()");
  }
  try {
    for (const width of [1366, 390]) {
      const mobile = width < 500;
      await cdp("Emulation.setDeviceMetricsOverride", { width, height: 844, deviceScaleFactor: 1, mobile });
      await cdp("Page.navigate", { url });
      await until(() => js('window.homeSendRpc?.subscribed && !!document.querySelector(".home")'));
      if (!mobile) {
        // 还没有会话就先选附件：暂存在本机，首条消息建好会话后上传并随消息发出 / Staged before the first session exists.
        await js(`{
          const input = document.querySelector('.composer input[type=file]');
          const files = new DataTransfer();
          files.items.add(new File(["plan"], "plan.txt", {type:"text/plain"}));
          input.files = files.files;
          input.dispatchEvent(new Event("change", {bubbles:true}));
        }`);
        await until(() => js('!!document.querySelector(".attachment-card.is-staged")'));
      }
      await fill(input, "submitted once");
      await js(send + ".click()");
      await until(() => js("!!homeSendRpc.listeners.create"));
      await submitAgain();
      if (mobile) await fill(input, "not submitted");
      await js('homeSendRpc.finish("create")');
      await until(() => js("homeSendRpc.listeners.directory && !!homeSendRpc.listeners.turn"));
      assert.equal(await js(send + ".disabled"), true, "the send lock follows the new session id");
      await submitAgain();
      assert.equal(await js("homeSendRpc.creates"), 1);
      assert.deepEqual(await sends(), [
        ["first", "1", [{ type: "text", text: "submitted once" }], mobile ? [] : ["first-attachment"]],
      ]);

      await js(`{
        const input = document.querySelector('.composer input[type=file]');
        const files = new DataTransfer();
        files.items.add(new File(["fixture"], "next-draft.txt", {type:"text/plain"}));
        input.files = files.files;
        input.dispatchEvent(new Event("change", {bubbles:true}));
      }`);
      await until(() => js('!!document.querySelector(".attachment-card.is-ready")'));
      await js('homeSendRpc.finish("directory")');
      await pickSession("other", mobile);
      await fill(input, "other session draft");
      await js('homeSendRpc.finish("turn")');
      assert.equal(await value(input), "other session draft");
      await pickSession("first", mobile);
      assert.equal(await value(input), mobile ? "not submitted" : "");
      assert.equal(await js('!!document.querySelector(".attachment-card.is-ready")'), true);
      assert.equal((await sends()).length, 1, "neither a directory refresh nor an edit submits a second turn");
      console.log(
        width + "px: first send retains original text/target, subsequent draft and attachment survive the receipt",
      );
      if (mobile) {
        // 手机底部导航：可见、四个入口；“会话”弹层可用返回键关掉 / Phone bottom nav; Back closes the sessions sheet.
        assert.equal(await js('getComputedStyle(document.querySelector(".bottom-nav")).display'), "flex");
        assert.deepEqual(await js('[...document.querySelectorAll(".bottom-nav-item")].map(b=>b.textContent.trim())'), [
          "对话",
          "会话",
          "账本",
          "设置",
        ]);
        await js("document.activeElement?.blur()");
        for (const t of ["dark", "light"]) {
          await js("document.documentElement.dataset.theme=" + JSON.stringify(t));
          await shot("app-mobile-" + t);
        }
        await js('[...document.querySelectorAll(".bottom-nav-item")].find(b=>b.textContent.trim()==="会话").click()');
        await until(() => js('document.querySelectorAll("[role=dialog]").length===1'));
        await shot("app-mobile-sessions-sheet");
        await js("history.back()");
        await until(() => js('document.querySelectorAll("[role=dialog]").length===0'));
        assert.match(await js("location.href"), /^http/);
        // 同一拍里关弹层、开面板（会话弹层开着时点底栏“账本”）：面板不能被弹层的延迟回退带走 / Sheet closed and panel opened in one tick.
        await js('[...document.querySelectorAll(".bottom-nav-item")].find(b=>b.textContent.trim()==="会话").click()');
        await until(() => js('document.querySelectorAll("[role=dialog]").length===1'));
        await js('[...document.querySelectorAll(".bottom-nav-item")].find(b=>b.textContent.trim()==="账本").click()');
        await new Promise((resolve) => setTimeout(resolve, 300));
        assert.equal(
          await js('!!document.querySelector(".side-panel")'),
          true,
          "panel survives the sheet's deferred back",
        );
        assert.equal(await js('document.querySelectorAll(".sheet").length'), 0, "the sessions sheet closed");
        await js("history.back()");
        await until(() => js('!document.querySelector(".side-panel")'));
        assert.match(await js("location.href"), /^http/);
        console.log(
          "390px: bottom navigation shows four entries, Back closes the sessions sheet, sheet-to-panel keeps the panel",
        );
      } else {
        await shot("app-desktop");
      }
    }
  } finally {
    await cdp("Page.removeScriptToEvaluateOnNewDocument", { identifier });
  }
}
