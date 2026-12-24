import assert from "node:assert/strict";
import { mock, type TestContext, test } from "node:test";
import type { AppState, DurableEvent, SessionView, TimelineMessage } from "../../src/types.ts";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();
const { createRoot, createSignal } = await load("solid-js");
const { ARCHIVED_SEND_HINT } = await load("/src/lib/errors.ts");
const { RpcError, RpcUnconfirmedError } = await load("/src/rpc/codec.ts");
const { createInitialState } = await load("/src/state/selectors.ts");
const { SessionRevisions } = await load("/src/state/revisions.ts");
const { ComposerDrafts } = await load("/src/features/composer/composerDrafts.ts");
const { ROUTE_CHECKING_HINT } = await load("/src/features/composer/createSendChecks.ts");
const { UNCONFIRMED_SEND_HINT } = await load("/src/features/composer/createSendState.ts");
const { createComposerSubmit } = await load("/src/features/composer/createComposerSubmit.ts");

const session = (session_id: string, fields: Partial<SessionView> = {}) =>
  ({ session_id, title: session_id, lastSeq: "4", events: [], ...fields }) as unknown as SessionView;
const refused = () => new RpcError(-32000, "SESSION_BUSY", "turn.send", "SESSION_BUSY");
const unanswered = () => new RpcUnconfirmedError("turn.send", "连接已断开");
const submit = { preventDefault() {} } as Event;

type Sent = { method: string; params: Record<string, any>; commandId?: string };

/** The composer of a page that shows the session s1 on a server that takes every message. A test changes what it needs. */
async function withComposer(
  run: (page: {
    composer: any;
    drafts: InstanceType<typeof ComposerDrafts>;
    /** Every request to the server. */
    sent: Sent[];
    notices: string[];
    feedback: () => string;
    /** The next answers of the server. Each comes three minutes late, after the last retry. */
    answers: (() => unknown)[];
    state: () => AppState;
    change: (patch: Partial<AppState>) => void;
    /** Whose drafts the page holds. */
    owner: { id: string };
  }) => Promise<void>,
  overrides: Record<string, unknown> = {},
) {
  mock.timers.enable({ apis: ["Date"], now: Date.now() });
  await createRoot(async (dispose: () => void) => {
    const [state, setState] = createSignal({
      ...createInitialState(),
      sessions: { s1: session("s1"), s2: session("s2") },
      activeSessionId: "s1",
    });
    state().connection.device = { id: "dev", scopes: ["send"] };
    const change = (patch: Partial<AppState>) => setState((now: AppState) => ({ ...now, ...patch }));
    const [feedback, setActionFeedback] = createSignal("");
    const sent: Sent[] = [];
    const notices: string[] = [];
    const answers: (() => unknown)[] = [];
    const drafts = new ComposerDrafts();
    const owner = { id: "dev" };
    const activeSession = () => state().sessions[state().activeSessionId ?? ""] ?? null;
    const composer = createComposerSubmit({
      client: {
        initResult: { device: { id: "dev" } },
        isConnected: true,
        mutate: async (method: string, params: Record<string, any>, options?: { commandId?: string }) => {
          sent.push({ method, params, commandId: options?.commandId });
          const answer = await (answers.shift() ?? (() => ({ seq: "5" })))();
          mock.timers.setTime(Date.now() + 180_000);
          if (answer instanceof Error) throw answer;
          return answer;
        },
      },
      state,
      dispatch: (action: { type: string; message?: string; sessionId?: string }) => {
        if (action.type === "notice.push") notices.push(action.message!);
        else if (action.type === "session.select") {
          const id = action.sessionId!;
          change({ activeSessionId: id, sessions: { ...state().sessions, [id]: state().sessions[id] ?? session(id) } });
        }
      },
      ready: () => true,
      running: () => false,
      view: () => "chat",
      authSession: () => ({ device_id: "dev", csrf_token: "csrf" }),
      activeSession,
      activeSessionId: () => state().activeSessionId,
      activeArchived: () => !!activeSession()?.archived,
      creating: () => false,
      providers: () => [],
      catalogState: () => "unknown",
      checkWaitExpired: () => true,
      providerStatus: () => undefined,
      currentTarget: () => ({ provider_id: "", model_id: "" }),
      isUnsupported: () => false,
      firstSession: { reset() {} },
      composerDrafts: drafts,
      sessionRevisions: new SessionRevisions(),
      homeWorkspace: () => "default",
      createDefaultSession: async () => ({ sessionId: "new", title: "会话 1", seq: "1" }),
      refreshSessionDirectory: async () => true,
      setSessionFilter: () => {},
      setSheet: () => {},
      actionFeedback: feedback,
      setActionFeedback,
      getDraftOwner: () => owner.id,
      ...overrides,
    });
    try {
      await run({ composer, drafts, sent, notices, feedback, answers, state, change, owner });
    } finally {
      dispose();
      mock.timers.reset();
    }
  });
}

/** Uploads end with `status`. */
function stubUploads(t: TestContext, status: number) {
  const before = Object.getOwnPropertyDescriptor(globalThis, "XMLHttpRequest");
  class Upload {
    status = status;
    responseText = JSON.stringify({ id: "file", session_id: "new", name: "a.txt", blob: { blake3: "x", bytes: 1 } });
    upload = {};
    onload?: () => void;
    open() {}
    setRequestHeader() {}
    abort() {}
    send() {
      queueMicrotask(() => this.onload?.());
    }
  }
  Object.assign(globalThis, { XMLHttpRequest: Upload });
  t.after(() => {
    if (before) Object.defineProperty(globalThis, "XMLHttpRequest", before);
    else delete (globalThis as Record<string, unknown>).XMLHttpRequest;
  });
}

test("what keeps a message here is said, and the text stays", async () => {
  const offline = (status: string) => (state: () => AppState) => {
    state().connection.status = status as AppState["connection"]["status"];
  };
  const cases: [text: string, overrides: Record<string, unknown>, why: string, prepare?: (s: any) => void][] = [
    ["x", { ready: () => false }, "正在连接服务，当前消息未发出，请连接恢复后重试", offline("connecting")],
    ["x", { ready: () => false }, "连接已断开，当前消息未发出，请等待重连后重试", offline("disconnected")],
    ["x", { isUnsupported: () => true }, "当前服务不支持发送消息，未发出"],
    ["x", { catalogState: () => "pending" }, ROUTE_CHECKING_HINT],
    ["x", { activeSession: () => session("s1", { archived: true }) }, ARCHIVED_SEND_HINT],
    [" ", {}, "请输入消息或添加附件后再发送"],
    ["x", { authSession: () => ({ device_id: "other" }) }, "登录状态已变化，消息未发出。请重新连接。"],
    ["x", { activeSession: () => null, creating: () => true }, "正在创建会话，请等待完成后再发送。"],
  ];
  for (const [text, overrides, why, prepare] of cases)
    await withComposer(async ({ composer, sent, feedback, state }) => {
      prepare?.(state);
      composer.setComposerText(text);
      await composer.handleSendTurn(submit);
      assert.equal(feedback(), why);
      assert.equal(composer.composerText(), text);
      assert.equal(sent.length, 0);
    }, overrides);
});

test("the word that the model is being checked goes away with the check", async () => {
  const [catalogState, setCatalogState] = createSignal("pending");
  await withComposer(
    async ({ composer, feedback }) => {
      composer.setComposerText("x");
      await composer.handleSendTurn(submit);
      assert.equal(feedback(), ROUTE_CHECKING_HINT);
      setCatalogState("loaded");
      assert.equal(feedback(), "");
    },
    { catalogState, providerStatus: () => ({ provider_id: "demo", available: true }) },
  );
});

test("a refused message stays in the field, and the next try is a new request", async () => {
  await withComposer(async ({ composer, sent, notices, feedback, answers }) => {
    composer.setComposerText("hello");
    composer.setDelivery("steer");
    answers.push(refused);
    await composer.handleSendTurn(submit);
    assert.equal(feedback(), "发送失败，请查看错误提示后重试");
    assert.deepEqual(notices, ["turn.send: SESSION_BUSY"]);
    assert.equal(composer.composerText(), "hello");
    assert.equal(composer.sendingSince().s1, undefined, "nothing is waited for");
    await composer.handleSendTurn(submit);
    assert.equal(feedback(), "");
    assert.equal(composer.composerText(), "");
    assert.equal(composer.sendingSince().s1.afterSeq, "4", "a run after event 4 answers this message");
    assert.deepEqual(sent[1].params, {
      session_id: "s1",
      content: [{ type: "text", text: "hello" }],
      delivery: "steer",
    });
    assert.notEqual(sent[1].commandId, sent[0].commandId);
  });
});

test("a message without an answer waits for the event of its command", async () => {
  await withComposer(async ({ composer, sent, feedback, answers }) => {
    composer.setComposerText("hello");
    answers.push(unanswered);
    await composer.handleSendTurn(submit);
    assert.equal(feedback(), UNCONFIRMED_SEND_HINT);
    assert.equal(composer.composerText(), "hello");
    const arrived = (command_id?: string) =>
      composer.reconcileUnconfirmedSends([
        { type: "input.enqueued", stream_id: "s1", data: { device_id: "dev", command_id } } as unknown as DurableEvent,
      ]);
    arrived("another");
    assert.ok(composer.currentUnconfirmedSend(), "the event of another message");
    arrived(sent[0].commandId);
    assert.equal(composer.currentUnconfirmedSend(), undefined);
    assert.equal(composer.composerText(), "");
    assert.equal(feedback(), "");
  });
});

test("a message without an answer is given up when the server refuses its command", async () => {
  await withComposer(async ({ composer, sent, feedback, answers }) => {
    composer.setComposerText("hello");
    answers.push(unanswered, refused);
    await composer.handleSendTurn(submit);
    await composer.handleSendTurn(submit);
    assert.equal(sent[1].commandId, sent[0].commandId);
    assert.equal(feedback(), "无法确认上一条消息，请查看错误提示");
    assert.equal(composer.currentUnconfirmedSend(), undefined);
    assert.equal(composer.composerText(), "hello");
  });
});

test("an unanswered “继续” keeps its command for a retry instead of claiming it was not sent", async () => {
  await withComposer(async ({ composer, sent, feedback, answers }) => {
    answers.push(unanswered);
    await composer.sendContinue();
    assert.equal(feedback(), UNCONFIRMED_SEND_HINT);
    assert.equal(composer.currentUnconfirmedSend()?.commandId, sent[0].commandId);

    composer.setComposerText("正在写的下一条");
    await composer.handleSendTurn(submit);
    assert.deepEqual(sent[1], sent[0], "the retry confirms the same command");
    assert.equal(composer.currentUnconfirmedSend(), undefined);
    assert.equal(composer.composerText(), "正在写的下一条", "the user's own draft is untouched");
    assert.equal(composer.sendingSince().s1.afterSeq, "4", "a run after event 4 answers this send");

    answers.push(refused);
    await composer.sendContinue();
    assert.match(feedback(), /“继续”未发出/, "a definite refusal still says it was not sent");
    assert.equal(composer.currentUnconfirmedSend(), undefined);
  });
});

test("one message at a time in a session, and after three seconds the page says that it waits", async () => {
  await withComposer(async ({ composer, sent, feedback, answers, change }) => {
    mock.timers.reset();
    mock.timers.enable({ apis: ["Date", "setTimeout"], now: Date.now() });
    let finish = () => {};
    answers.push(() => new Promise<void>((done) => (finish = done)));
    composer.setComposerText("first");
    const sending = composer.handleSendTurn(submit);
    assert.equal(composer.sending(), true);
    await composer.handleSendTurn(submit);
    assert.equal(feedback(), "上一条消息仍在发送中，请等待服务端确认后再发");
    assert.equal(sent.length, 1);
    change({ activeSessionId: "s2" });
    assert.equal(composer.sending(), false, "another session can send");
    change({ activeSessionId: "s1" });
    mock.timers.tick(3000);
    assert.match(feedback(), /^正在等待服务端确认发送/);
    finish();
    await sending;
    assert.equal(feedback(), "");
    assert.equal(composer.sending(), false);
  });
});

test("the first message goes to the session that is made for it", async () => {
  await withComposer(async ({ composer, sent, feedback, state, change }) => {
    change({ activeSessionId: null });
    composer.setComposerText("hello");
    await composer.handleSendTurn(submit);
    assert.equal(state().activeSessionId, "new");
    assert.deepEqual([sent.length, sent[0].params.session_id], [1, "new"]);
    assert.equal(composer.composerText(), "");
    assert.equal(feedback(), "");
  });
});

test("the first message waits in its session when the page went elsewhere meanwhile", async () => {
  let leave = () => {};
  const createDefaultSession = async () => {
    leave();
    return { sessionId: "new", title: "会话 1", seq: "1" };
  };
  const from = async (away: (page: { change: (patch: Partial<AppState>) => void; owner: { id: string } }) => void) => {
    let result: { feedback: string; open: string | null; kept: string } | undefined;
    await withComposer(
      async ({ composer, drafts, sent, feedback, state, change, owner }) => {
        change({ activeSessionId: null });
        composer.setComposerText("hello");
        leave = () => away({ change, owner });
        await composer.handleSendTurn(submit);
        assert.equal(sent.length, 0);
        assert.equal(composer.sending(), false);
        result = { feedback: feedback(), open: state().activeSessionId, kept: drafts.get("new") };
      },
      { createDefaultSession },
    );
    return result!;
  };
  assert.deepEqual(await from(({ change }) => change({ activeSessionId: "s2" })), {
    feedback: "已创建「会话 1」，消息未发出，请回到该会话核对草稿后发送。",
    open: "s2",
    kept: "hello",
  });
  assert.deepEqual(
    await from(({ owner }) => {
      owner.id = "other";
    }),
    { feedback: "登录设备已变化，未继续发送。", open: null, kept: "" },
  );
});

test("the files of the first message are uploaded to its session before it is sent", async (t) => {
  for (const [status, sent, feedback] of [
    [200, [["file"]], ""],
    [500, [], "已创建「会话 1」，但附件上传失败，消息未发出；在附件上点“重试”后再发送。"],
  ] as const) {
    stubUploads(t, status);
    await withComposer(async (page) => {
      page.change({ activeSessionId: null });
      page.composer.attachmentDrafts.add([new File(["a"], "a.txt", { type: "text/plain" })]);
      await page.composer.handleSendTurn(submit);
      assert.deepEqual(
        page.sent.map((request) => request.params.attachments),
        sent,
      );
      assert.equal(page.feedback(), feedback);
      assert.equal(page.composer.attachmentDrafts.items().length, status === 200 ? 0 : 1);
    });
  }
});

test("a withdrawn message comes back into an empty field only", async () => {
  await withComposer(async ({ composer, feedback }) => {
    const message = (fields: Partial<TimelineMessage> = {}) =>
      ({ session_id: "s1", text: "withdrawn", ...fields }) as TimelineMessage;
    for (const other of [message({ session_id: "s2" }), message({ contentDeferred: true })]) {
      composer.restoreWithdrawnDraft(other);
      assert.equal(feedback(), "当前无法恢复这条消息，请切回原会话并检查正文或附件。");
      assert.equal(composer.composerText(), "");
    }
    composer.restoreWithdrawnDraft(message());
    assert.equal(feedback(), "已恢复到草稿，未发送");
    assert.equal(composer.composerText(), "withdrawn");
    composer.restoreWithdrawnDraft(message({ text: "another" }));
    assert.equal(feedback(), "当前有草稿或发送操作，未覆盖。可以复制原文。");
    assert.equal(composer.composerText(), "withdrawn");
  });
});
