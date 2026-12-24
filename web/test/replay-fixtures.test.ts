import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test, { after } from "node:test";
import { renderToString } from "solid-js/web";
import type { Plugin } from "vite";
import solid from "vite-plugin-solid";
import { getSessionTimelineProjection, turnFlow } from "../src/turnCore.ts";
import { type ReplayFixture, replaySession } from "./replay/replay.ts";
import { createServer } from "./viteServer.ts";

// Opt-in negative control, scoped to this Vite module graph. Deliberately bypass
// formatting at the actual card call site without editing a production file.
const rawReadMutation: Plugin = {
  name: "replay-raw-read-negative-control",
  enforce: "pre",
  transform(source, id) {
    if (!id.replaceAll("\\", "/").endsWith("/src/ToolActivity.tsx")) return;
    const call =
      'formatToolDisplay(tool().display,label())??(tool().output!=null?formatToolOutput(tool().output,label()):String(tool().error??"等待工具结果"))';
    assert.ok(source.includes(call), "Update the negative control for the current tool card call site");
    return source.replace(call, '(tool().name === "read" ? String(tool().output) : (' + call + "))");
  },
};
const vite = await createServer({
  configFile: false,
  plugins: [...(process.env.HARNESS_REPLAY_RAW_READ === "1" ? [rawReadMutation] : []), solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const { ReplayTimeline } = await vite.ssrLoadModule("/test/replay/ReplayTimeline.tsx");
const { ToolCard } = await vite.ssrLoadModule("/src/ToolActivity.tsx");

test("MCP card renders the text of tool.state display and legacy output", () => {
  const name = "mcp__anode_seat_status";
  const raw = JSON.stringify({ content: [{ type: "text", text: '{"ready":true}' }] });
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
    assert.match(html, /class="k" title="mcp__anode__seat_status">工具<\/span>/, name);
  }
});

const fixtureDir = new URL("./fixtures/replay/", import.meta.url);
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
const render = (name: string) =>
  renderToString(() => ReplayTimeline({ session: get(name).session })).replace(/<!--[\s\S]*?-->/g, "");
const cards = (html: string, cls: string) =>
  [...html.matchAll(/<details\b[^>]*class="([^"]*)"[^>]*>[\s\S]*?<\/details>/g)]
    .filter((match) => match[1].split(/\s+/).includes(cls))
    .map((match) => match[0]);
const visible = (html: string) => html.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ");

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
  assert.equal(turnFlow(getSessionTimelineProjection(session.events).byOwner.get(id) ?? [])[0]?.kind, "text");
  const html = render("job-notification");
  assert.match(
    html,
    /<article\b[^>]*class="msg job-notification"[^>]*>[\s\S]*?系统通知[\s\S]*?后台作业 build 已结束。<\/div><\/article>[\s\S]*?构建成功。/,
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
    assert.match(visible(view), /系统通知[\s\S]*输入 128 · 缓存读 25% · 输出 17/);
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
    /<span class="k" title="read">读取<\/span>/.test(card),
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
  const events = getSessionTimelineProjection(session.events).byOwner.get(firstUser.message_id);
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
  const text = visible(prefetch[0]);
  assert.match(text, /已注入 2 段代码/);
  assert.match(text, /890 ms/);
  assert.match(text, /结论 已注入 2 段代码/);
  // Legacy timing events lack input_id/call_id. Don't invent an association:
  // current cards show total runtime, not the unlinked historical API timing.
  assert.ok(
    get("prefetch-local").session.events.some(
      (e) => e.type === "prefetch.timing" && e.data.decision_api_ms === 885 && !e.data.input_id,
    ),
  );
  assert.match(text, /scheduler\.rs 第 440–520 行/);
  assert.match(text, /scheduler\.rs 第 1–99 行/);
});

test("read-rpc: pass card retains phase, reason, timing and path without merging turns", () => {
  const prefetch = cards(render("read-rpc"), "prefetch-card");
  assert.equal(prefetch.length, 3);
  const text = visible(prefetch[0]);
  assert.match(text, /预取 未注入预取证据 · 决策 1772ms 77 ms/);
  assert.match(text, /精确定位 未命中/);
  assert.match(text, /子代理 因成本跳过（主模型不比子代理贵，预取不省钱）/);
  assert.match(text, /结论 未注入预取证据/);
  assert.match(text, /路径 未注入/);
  assert.doesNotMatch(text, /已跳过|不需要/);
  assert.match(text, /成本判断 主模型不比子代理贵，预取不省钱/);
  assert.match(text, /决策耗时 1772 ms/);
});

test("prefetch-subagent: renders the actual subagent and its injected slice", () => {
  const html = render("prefetch-subagent");
  assert.equal(cards(html, "subagent-card").length, 1);
  assert.match(visible(html), /子代理结论/);
  assert.match(visible(html), /src\/scheduler\.rs 第 440–440 行/);
});

test("bash-failure: two failed calls retain diagnostic output and the last call succeeds", () => {
  const bash = cards(render("bash-failure"), "tool-card").filter((card) =>
    /<span class="k" title="bash">运行<\/span>/.test(card),
  );
  assert.equal(bash.length, 3);
  assert.ok(bash.slice(0, 2).every((card) => /is-failed/.test(card) && /<pre\b[^>]*>[^<]+/.test(card)));
  assert.match(visible(bash[2]), /运行 完成/);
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
  const html = renderToString(() => ReplayTimeline({ session: legacySession })).replace(/<!--[\s\S]*?-->/g, "");
  const read = cards(html, "tool-card").find((card) => /<span class="k" title="read">读取<\/span>/.test(card));
  assert.ok(read);
  const pre = /<pre\b[^>]*>([\s\S]*?)<\/pre>/.exec(read)?.[1];
  assert.ok(pre);
  assert.match(pre, /rpc\.rs · 第 1–30 行/);
  assert.ok(!pre.includes("blake3") && !pre.includes("\\r\\n"));
});

test("read-rpc and prefetch-subagent: render per-turn usage lines and server-formatted grep display", () => {
  const readHtml = render("read-rpc");
  assert.match(visible(readHtml), /输入 10\.3k · 缓存读 98% · 写 0 · 输出 412/);
  assert.match(visible(readHtml), /输入 6k · 缓存读 97% · 写 0 · 输出 320/);

  const subHtml = render("prefetch-subagent");
  const grepCard = cards(subHtml, "tool-card").find((card) => /<span class="k" title="grep">搜索<\/span>/.test(card));
  assert.ok(grepCard);
  assert.match(grepCard, /data-tool-kind="grep"/);
  assert.match(grepCard, /命中 1 处/);
  assert.match(grepCard, /480: pub fn settle_timeout_window/);
  assert.ok(!grepCard.includes("9a68979c"));
  assert.match(subHtml, /class="turn-usage is-cache-miss"/);
  assert.match(visible(subHtml), /输入 1\.8k · 缓存读 0% · 写 1\.6k · 输出 260/);
});

test("job.bridge: render a typed, collapsed result, without changing delivery or quota text", () => {
  const { fixture } = get("job-notification");
  for (const [kind, job_kind, status, label] of [
    ["job.bridge", "run_code", "succeeded", "执行成功"],
    ["job.bridge", "exec", "failed", "执行失败"],
    ["job.bridge", "exec", "cancelled", "已取消"],
    ["quota.wrap", "quota.wrap", "ready", ""],
  ]) {
    const raw = label ? '{"logs":["large raw output"],"ok":false}' : "额度提醒";
    const copy = structuredClone(fixture);
    for (const e of copy.events) {
      if (e.data.role !== "system_notification") continue;
      e.data.text = raw;
      // A replay can have metadata only on enqueue, not on finalization.
      if (e.type === "input.enqueued") Object.assign(e.data.notification, { kind, job_kind, status });
      else delete e.data.notification;
    }
    const session = replaySession(copy);
    const html = renderToString(() => ReplayTimeline({ session })).replace(/<!--[\s\S]*?-->/g, "");
    assert.equal(session.messages.filter((m) => m.text === raw).length, 1);
    assert.equal(html.match(/class="msg job-notification/g)?.length, 1);
    assert.equal(html.match(/class="turn-usage/g)?.length, 1);
    if (label) {
      assert.match(html, /后台任务/);
      assert.ok(html.includes(job_kind + " · " + label));
      assert.match(html, /<details[^>]*class="raw"><summary[^>]*>查看原始输出/);
      assert.doesNotMatch(html, /large raw output/);
    } else {
      assert.match(html, /系统通知[\s\S]*额度提醒/);
      assert.doesNotMatch(html, /查看原始输出/);
    }
  }
});

test("failed plain input may be restored, not resent; uncertain, attached, partial or busy have no retry action", async () => {
  const { MessageList } = await vite.ssrLoadModule("/src/Messages.tsx");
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
    assert.equal(html.includes("恢复到草稿后重试"), variant === "failed", variant);
    assert.doesNotMatch(html, /钉住/);
    assert.equal(restored, 0);
  }
});
