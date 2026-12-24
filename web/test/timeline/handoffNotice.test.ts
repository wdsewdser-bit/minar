import assert from "node:assert/strict";
import test from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { explainError } from "../../src/lib/errors.ts";
import { backendNotices } from "../../src/state/selectors.ts";

test("shows the automatic handoff grace notice until input, cancellation, or the next run", () => {
  const event = (type: string, data: Record<string, unknown> = {}) =>
    ({ type, data, run_id: "run" }) as Parameters<typeof backendNotices>[0][number];
  const message = "将自动换窗；5 秒内发送消息可取消。";
  const planned = event("context.bridge_auto_handoff_planned", { message });
  assert.deepEqual(backendNotices([planned]), [message]);
  for (const type of ["input.enqueued", "context.bridge_auto_handoff_cancelled", "run.started"]) {
    assert.deepEqual(backendNotices([planned, event(type)]), [], type);
  }
});

test("a requested continuation that did not start, and a turn that was not stored, are explained after the reply", () => {
  let seq = 0;
  const event = (type: string, data: Record<string, unknown> = {}) => {
    seq += 1;
    return {
      event_id: `e${seq}`,
      stream_id: "s",
      gseq: String(seq),
      seq: String(seq),
      event_version: 1,
      at_ms: seq,
      type,
      data,
      run_id: "run",
    } as Parameters<typeof backendNotices>[0][number];
  };
  const skipped =
    "没有自动继续：这条回答的结尾在等你答复 / Not continued automatically: the reply ends by waiting for you";
  const events = [
    event("input.enqueued", { input_id: "m1", content: "go" }),
    event("message.finalized", { message_id: "m1", role: "user", content: "go" }),
    event("run.started", { run_id: "run", input_ids: ["m1"] }),
    event("run.finished", { status: "succeeded" }),
    event("provider.warning", {
      code: "TURN_PERSIST_SKIPPED",
      message: "store turn commit skipped: connection timeout",
    }),
    event("context.bridge_auto_handoff_skipped", { source: "claude_sdk", message: skipped }),
    event("context.bridge_auto_handoff_skipped", { source: "claude_sdk" }),
  ];
  const { tailNoticesByAnchor, leadingNoticesByAnchor } = getSessionTimelineProjection(events);
  const shown = [...tailNoticesByAnchor.values()].flat().map(explainError);
  assert.equal(leadingNoticesByAnchor.size, 0);
  assert.equal(shown.length, 2, shown.join("\n"));
  assert.match(shown[0], /没存进数据库.*重启后/);
  // The English half of a server text is not shown.
  assert.equal(shown[1], skipped.split(" / ")[0]);
});

test("a session notice that arrives while the session is open reaches the page", () => {
  const warning = (seq: number, message: string) =>
    ({
      event_id: `e${seq}`,
      stream_id: "s",
      gseq: String(seq),
      seq: String(seq),
      event_version: 1,
      at_ms: seq,
      type: "provider.warning",
      data: { code: "MODEL_FALLBACK", message },
    }) as Parameters<typeof backendNotices>[0][number];
  const log = [warning(1, "first")];
  const shown = getSessionTimelineProjection(log).orphanNotices;
  assert.equal(shown.length, 1);
  log.push(warning(2, "second"));
  // The page reads the list through a memo: the same array would count as "nothing changed".
  const next = getSessionTimelineProjection(log).orphanNotices;
  assert.notEqual(next, shown);
  assert.deepEqual([shown.length, next.length], [1, 2]);
});
