import assert from "node:assert/strict";
import test from "node:test";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { windowSwitchDetail } from "../../src/features/timeline/windowSwitch.ts";
import type { DurableEvent } from "../../src/types.ts";

const ev = (seq: number, type: string, data: Record<string, unknown>) =>
  ({
    event_id: `e${seq}`,
    stream_id: "s",
    seq: String(seq),
    gseq: String(seq),
    at_ms: seq,
    type,
    data,
  }) as DurableEvent;
const windowSwitch = (seq: number, epoch_id?: string) =>
  ev(seq, "context.activated", { reason: "skeletal_handoff", epoch_id, active_message_ids: [] });
const handoff = (seq: number, epoch_id: string, reason: string, input_tokens: number) =>
  ev(seq, "context.bridge_handoff", { epoch_id, reason, input_tokens });
const cards = (events: DurableEvent[]) =>
  turnFlow(events).flatMap((segment) => (segment.kind === "window" ? [segment.detail] : []));

test("a window card shows only the reason of its own handoff", () => {
  const events = [windowSwitch(1, "first"), windowSwitch(2, "second"), handoff(3, "second", "force", 200_000)];
  const second = "超过上限，自动换窗 · 换窗前约 200k tokens";
  assert.deepEqual(cards(events), ["", second]);

  // The reason of the first window arrives last, and one that names no known window changes nothing.
  const late = [...events, handoff(4, "first", "requested", 90_000), handoff(5, "elsewhere", "force", 1_000)];
  assert.deepEqual(cards(late), ["模型记账后主动换窗 · 换窗前约 90k tokens", second]);
});

test("a window card without an epoch keeps an empty reason", () => {
  assert.deepEqual(cards([windowSwitch(1), handoff(2, "first", "force", 5_000)]), [""]);
});

test("a window card between two turns words the reason like one inside a turn", () => {
  const events = [
    windowSwitch(1, "first"),
    handoff(2, "first", "force", 120_400),
    handoff(3, "second", "requested", 1),
  ];
  assert.equal(windowSwitchDetail(events[0], events), cards(events)[0]);
});
