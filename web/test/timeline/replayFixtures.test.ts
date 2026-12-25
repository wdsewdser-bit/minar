import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import { renderToString } from "solid-js/web";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { htmlOf, visibleText } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";
import { type ReplayFixture, replaySession } from "../replay/replay.ts";

const { load, openTools } = await ssrServer();
const { ReplayTimeline } = await load("/test/replay/ReplayTimeline.tsx");
const { ToolCard } = await load("/src/features/timeline/ToolCard.tsx");

test("MCP card renders the text of tool.state display and legacy output", () => {
  const name = "mcp__anode_seat_status";
  const raw = JSON.stringify({ content: [{ type: "text", text: '{"ready":true}' }] });
  openTools([{ data: { call_id: "mcp-fixture" } }]);
  for (const display of [{ kind: "json", summary: "{", body: raw }, undefined]) {
    const html = renderToString(() =>
      ToolCard({
        now: 0,
        tool: { name, call_id: "mcp-fixture", state: "completed", output: raw, display },
      }),
    );
    const body = html.match(/<pre[^>]*>([\s\S]*?)<\/pre>/)?.[1]?.replace(/<!--[\s\S]*?-->/g, "");
    assert.equal(body, '{\n  "ready": true\n}');
  }
});

test("legacy and current MCP tool events render the same canonical card label", () => {
  for (const name of [
    "mcp__anode__seat_status",
    "mcp__anode_seat_status",
    "mcp_harness_mcp__anode__seat_status",
    "mcp__harness__mcp__anode__seat_status",
  ]) {
    const html = renderToString(() => ToolCard({ now: 0, tool: { name, call_id: "legacy", state: "completed" } }));
    assert.match(html, /class="k" title="mcp__anode__seat_status">Tool<\/span>/, name);
  }
});

const fixtureDir = new URL("../fixtures/replay/", import.meta.url);
const sessions = new Map(
  readdirSync(fixtureDir)
    .filter((name) => name.endsWith(".json"))
    .map((file) => {
      const fixture = JSON.parse(readFileSync(new URL(file, fixtureDir), "utf8")) as ReplayFixture;
      return [file.slice(0, -5), { fixture, session: replaySession(fixture) }];
    }),
);
const get = (name: string) => {
  const entry = sessions.get(name);
  assert.ok(entry, "Missing " + name);
  return entry;
};
const render = (name: string) => {
  const { session } = get(name);
  openTools(session.events);
  return htmlOf(() => ReplayTimeline({ session }));
};
const cards = (html: string, cls: string) =>
  [...html.matchAll(/<details\b[^>]*class="([^"]*)"[^>]*>[\s\S]*?<\/details>/g)]
    .filter((match) => match[1].split(/\s+/).includes(cls))
    .map((match) => match[0]);

for (const [name, { fixture, session }] of sessions) {
  test(name + ": replays the whole stream through the reducer and renders messages", () => {
    assert.equal(session.session_id, fixture.stream_id);
    assert.deepEqual(
      session.events.map((e) => e.event_id),
      fixture.events.map((e) => e.event_id),
    );
    assert.equal(session.lastEventGseq, fixture.events.at(-1)?.gseq);
    assert.match(render(name), /class="msg msg-user/);
  });
}

test("job-notification: the unique system card owns its model reply and per-turn usage", () => {
  const { session } = get("job-notification");
  const id = "jmsg_notif-job-build";
  const messages = session.messages.filter((m) => m.message_id === id);
  assert.equal(messages.length, 1);
  assert.equal(messages[0].role, "system_notification");
  assert.equal(messages[0].notification?.exit_code, 0);
  assert.equal(turnFlow(getSessionTimelineProjection(session.events).byAnchor.get(id) ?? [])[0]?.kind, "text");
  const html = render("job-notification");
  assert.match(
    html,
    /<article\b[^>]*class="msg job-notification"[^>]*>[\s\S]*?System notice[\s\S]*?后台作业 build 已结束。<\/div><\/article>[\s\S]*?构建成功。/,
  );
  assert.equal(html.match(/class="msg msg-user/g)?.length, 1);
  assert.equal(html.match(/class="msg job-notification/g)?.length, 1);

  // Usage belongs to the assistant footer, or to the notification turn if no reply is visible.
  const withoutAssistant = renderToString(() =>
    ReplayTimeline({
      session: { ...session, messages: session.messages.filter((m) => m.role !== "assistant") },
    }),
  );
  for (const view of [html, withoutAssistant]) {
    assert.equal(view.match(/class="turn-usage/g)?.length, 1);
    assert.equal(view.match(/class="msg msg-user/g)?.length, 1);
    assert.match(visibleText(view), /System notice[\s\S]*Input 128 · Cache read 25% · Output 17/);
  }
});

test("read-rpc: renders numbered source, not raw JSON", () => {
  const { fixture, session } = get("read-rpc");
  assert.ok(fixture.stream_id.startsWith("ses_f97b500e"));
  const raw = String(
    session.events.find((e) => e.type === "tool.state" && e.data.state === "completed" && e.data.name === "read")?.data
      .output,
  );
  // Protect the negative control from a fixture edited into already-formatted text.
  assert.ok(raw.includes("blake3") && raw.includes("\\r\\n"), "expected the real JSON wire shape");
  const read = cards(render("read-rpc"), "tool-card").find((card) =>
    /<span class="k" title="read">Read<\/span>/.test(card),
  );
  assert.ok(read, "read card not rendered");
  const pre = /<pre\b[^>]*>([\s\S]*?)<\/pre>/.exec(read)?.[1];
  assert.ok(pre, "no expanded-body output in read card");
  const rawMarkers = ["blake3", "\\r\\n"].filter((marker) => pre.includes(marker));
  assert.equal(rawMarkers.join(", "), "", "read card leaked raw JSON markers");
  assert.match(pre, /rpc\.rs · 第 1–30 行/);
  assert.match(pre, /^1: /m);
  assert.match(pre, /^30:/m);
});

test("read-rpc: first durable tool occupies its seq slot in the reply", () => {
  const { session } = get("read-rpc");
  const firstUser = session.messages.find((m) => m.role === "user");
  assert.ok(firstUser);
  const events = getSessionTimelineProjection(session.events).byAnchor.get(firstUser.message_id);
  assert.ok(events);
  const flow = turnFlow(events);
  assert.deepEqual(
    flow.slice(0, 3).map((segment) => segment.kind),
    ["tool", "reasoning", "text"],
  );
  assert.equal(flow[0].key, "12"); // first read state; completion at seq 13 must not add another row
  assert.equal(flow[1].key, "14");
  const first = render("read-rpc").split('class="msg msg-assistant turn-flow"')[1].split("</article>")[0];
  const tool = first.indexOf('class="flow-tool"');
  const thinking = first.indexOf('class="fold act thinking-fold"');
  const text = first.indexOf('class="msg-body"');
  assert.ok(
    tool >= 0 && tool < thinking && thinking < text,
    "read → thinking → text must appear in seq order in the reply",
  );
  assert.equal(first.match(/class="flow-tool"/g)?.length, 1);
});

test("prefetch-local: one card retains outcome, timings and each source slice", () => {
  const prefetch = cards(render("prefetch-local"), "prefetch-card");
  assert.equal(prefetch.length, 1);
  const text = visibleText(prefetch[0]);
  assert.match(text, /2 pieces of code added/);
  assert.match(text, /890 ms/);
  assert.match(text, /Result 2 pieces of code added/);
  // Legacy timing events lack input_id/call_id. Don't invent an association:
  // current cards show total runtime, not the unlinked historical API timing.
  assert.ok(
    get("prefetch-local").session.events.some(
      (e) => e.type === "prefetch.timing" && e.data.decision_api_ms === 885 && !e.data.input_id,
    ),
  );
  assert.match(text, /scheduler\.rs lines 440–520/);
  assert.match(text, /scheduler\.rs lines 1–99/);
});

test("read-rpc: pass card retains phase, reason, timing and path without merging turns", () => {
  const prefetch = cards(render("read-rpc"), "prefetch-card");
  assert.equal(prefetch.length, 3);
  const text = visibleText(prefetch[0]);
  assert.match(text, /Prefetch No evidence was added · decision 1772 ms 77 ms/);
  assert.match(text, /Exact places nothing found/);
  assert.match(
    text,
    /Subagent skipped because of the cost \(The main model costs no more than the subagent, so a prefetch saves nothing\)/,
  );
  assert.match(text, /Result No evidence was added/);
  assert.match(text, /Path Nothing added/);
  assert.doesNotMatch(text, /Skipped|Not needed/);
  assert.match(text, /Cost The main model costs no more than the subagent, so a prefetch saves nothing/);
  assert.match(text, /Decision time 1772 ms/);
});

test("prefetch-subagent: renders the actual subagent and its injected slice", () => {
  const html = render("prefetch-subagent");
  assert.equal(cards(html, "subagent-card").length, 1);
  assert.match(visibleText(html), /Result of the subagent/);
  assert.match(visibleText(html), /src\/scheduler\.rs lines 440–440/);
});

test("bash-failure: two failed calls retain diagnostic output and the last call succeeds", () => {
  const bash = cards(render("bash-failure"), "tool-card").filter((card) =>
    /<span class="k" title="bash">Shell<\/span>/.test(card),
  );
  assert.equal(bash.length, 3);
  assert.ok(bash.slice(0, 2).every((card) => /is-failed/.test(card) && /<pre\b[^>]*>[^<]+/.test(card)));
  assert.match(visibleText(bash[2]), /Shell Finished/);
});

test("attachments: the actual image and text metadata produce separate attachment UI", () => {
  const html = render("attachments");
  assert.match(html, /class="att image"[^>]*title="red-blue\.png"/);
  assert.match(html, /<img[^>]*alt="red-blue\.png"/);
  assert.match(html, /class="att file"[^>]*download="hello-attach-42\.txt"/);
});

test("read-rpc: legacy tool.state without display falls back cleanly to toolOutputCore", () => {
  const cloned = structuredClone(get("read-rpc").fixture);
  for (const e of cloned.events) {
    if (e.type === "tool.state") delete e.data.display;
  }
  const legacySession = replaySession(cloned);
  openTools(legacySession.events);
  const html = htmlOf(() => ReplayTimeline({ session: legacySession }));
  const read = cards(html, "tool-card").find((card) => /<span class="k" title="read">Read<\/span>/.test(card));
  assert.ok(read);
  const pre = /<pre\b[^>]*>([\s\S]*?)<\/pre>/.exec(read)?.[1];
  assert.ok(pre);
  assert.match(pre, /rpc\.rs · lines 1–30/);
  assert.ok(!pre.includes("blake3") && !pre.includes("\\r\\n"));
});

test("read-rpc and prefetch-subagent: render per-turn usage lines and server-formatted grep display", () => {
  const readHtml = render("read-rpc");
  assert.match(visibleText(readHtml), /Input 10\.3k · Cache read 98% · write 0 · Output 412/);
  assert.match(visibleText(readHtml), /Input 6k · Cache read 97% · write 0 · Output 320/);

  const subHtml = render("prefetch-subagent");
  const grepCard = cards(subHtml, "tool-card").find((card) => /<span class="k" title="grep">Search<\/span>/.test(card));
  assert.ok(grepCard);
  assert.match(grepCard, /data-tool-kind="grep"/);
  assert.match(grepCard, /命中 1 处/);
  assert.match(grepCard, /480: pub fn settle_timeout_window/);
  assert.ok(!grepCard.includes("9a68979c"));
  assert.match(subHtml, /class="turn-usage is-cache-miss"/);
  assert.match(visibleText(subHtml), /Input 1\.8k · Cache read 0% · write 1\.6k · Output 260/);
});

test("job.bridge: render a typed, collapsed result, without changing delivery or quota text", () => {
  const { fixture } = get("job-notification");
  for (const [kind, job_kind, status, label] of [
    ["job.bridge", "run_code", "succeeded", "Script · Succeeded"],
    ["job.bridge", "exec", "failed", "Command · Ended with an error"],
    ["job.bridge", "exec", "cancelled", "Command · Cancelled"],
    ["quota.wrap", "quota.wrap", "ready", ""],
  ]) {
    const raw = label ? '{"logs":["large raw output"],"ok":false}' : "额度提醒";
    const copy = structuredClone(fixture);
    for (const e of copy.events) {
      if (e.data.role !== "system_notification") continue;
      e.data.text = raw;
      // A replay can have metadata only on enqueue, not on finalization.
      if (e.type === "input.enqueued") Object.assign(e.data.notification as object, { kind, job_kind, status });
      else delete e.data.notification;
    }
    const session = replaySession(copy);
    const html = htmlOf(() => ReplayTimeline({ session }));
    assert.equal(session.messages.filter((m) => m.text === raw).length, 1);
    assert.equal(html.match(/class="msg job-notification/g)?.length, 1);
    assert.equal(html.match(/class="turn-usage/g)?.length, 1);
    if (label) {
      assert.match(html, /Background job/);
      assert.ok(html.includes(label));
      assert.match(html, /<details[^>]*class="raw"><summary[^>]*>Raw output/);
      assert.doesNotMatch(html, /large raw output/);
    } else {
      assert.match(html, /System notice[\s\S]*额度提醒/);
      assert.doesNotMatch(html, /Raw output/);
    }
  }
});

test("the card of a background job says what the job was for", () => {
  const { fixture } = get("job-notification");
  const card = (job_kind: string, command?: string, rationale?: string) => {
    const [request, ...rest] = structuredClone(fixture.events);
    const step = (type: string, data: object, run_id?: string) =>
      ({ ...request, type, run_id, data }) as typeof request;
    const job = { background: true, call_id: "c1", job_id: "build" };
    // The order of a real job: it is there before its call shows, and it ends after the run that started it.
    const events = [
      request,
      step("run.started", { input_ids: ["inp_request"] }, "run_build"),
      step("job.changed", { ...job, state: "running" }),
      step("tool.state", { call_id: "c1", name: job_kind, state: "running", rationale }),
      step("run.finished", { status: "succeeded" }, "run_build"),
      step("tool.state", { call_id: "c1", name: job_kind, state: "completed" }),
      step("job.changed", { ...job, state: "succeeded" }),
      ...rest,
    ];
    events.forEach((e, i) => {
      e.event_id = `evt_${i}`;
      e.seq = e.gseq = String(i + 1);
      const notice = e.data.notification as object | undefined;
      if (notice) Object.assign(notice, { kind: "job.bridge", job_kind, command });
    });
    const html = htmlOf(() => ReplayTimeline({ session: replaySession({ ...fixture, events }) }));
    return visibleText(html.match(/<article\b[^>]*job-notification[\s\S]*?<\/article>/)?.[0] ?? "");
  };
  const code = "const r = await h.sh('npm test');";
  assert.match(card("run_code", code, "构建并测试"), /构建并测试 · Succeeded/);
  assert.match(card("run_code", code), /Script · Succeeded/);
  assert.match(card("exec", "npm run build\nnpm test"), /npm run build · Succeeded/);
  assert.match(card("exec"), /Command · Succeeded/);
});

test("failed plain input may be restored, not resent; uncertain, attached, partial or busy have no retry action", async () => {
  const { MessageList } = await load("/src/features/timeline/MessageList.tsx");
  const base = get("job-notification").session;
  for (const variant of ["failed", "uncertain", "partial", "attachment", "busy", "deferred"]) {
    const message = {
      ...base.messages[0],
      status: variant === "uncertain" || variant === "partial" ? variant : "failed",
      failureReason: "error",
      contentDeferred: variant === "deferred",
      attachments:
        variant === "attachment"
          ? [{ name: "file", id: "a", session_id: "s", blob: { bytes: 10, media_type: "text/plain", blake3: "x" } }]
          : [],
    };
    let restored = 0;
    const html = renderToString(() =>
      MessageList({
        session: { ...base, messages: [message], activeRunId: variant === "busy" ? "run" : null, events: [] },
        live: [],
        waiting: null,
        noProvider: false,
        unsupported: () => true,
        onRestoreFailed: () => restored++,
      }),
    );
    assert.equal(
      html.includes("Put it back into the draft to try again (it is not sent by itself)"),
      variant === "failed",
      variant,
    );
    assert.doesNotMatch(html, /Pin/);
    assert.equal(restored, 0);
  }
});
