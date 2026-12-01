import test from "node:test";
import assert from "node:assert/strict";
import { backendNotices } from "../src/stateCore.ts";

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
