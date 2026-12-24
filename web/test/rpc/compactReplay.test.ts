import assert from "node:assert/strict";
import { test } from "node:test";
import { undoableRevert } from "../../src/features/revert/revertFlow.ts";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { BaselineAssembler } from "../../src/rpc/baseline.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { backgroundJobsFromEvents, createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { orderedEvent } from "../helpers/events.ts";

test("a compact replay restores texts, timeline, jobs, ledger, quota and revert", () => {
  const row = (n: number, type: string, data: Record<string, unknown>) =>
    orderedEvent(String(n), String(n), type, data);
  const reasoning = "中文🦀".repeat(40);
  const text = "same durable text ".repeat(20);
  const context = {
    context_tokens: 11,
    context_window: 88,
    used_percent: 12.5,
    source: "reported_canonical",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 123,
  };
  const lease = {
    job_id: "bg",
    background: true,
    kind: "exec",
    state: "running",
    command_summary: "background command",
  };
  const done = { job_id: "bg", background: true, state: "succeeded", output_summary: "result" };
  const final = { message_id: "assistant", role: "assistant", reasoning, text, raw_thinking_tokens: 8 };
  const full = [
    row(1, "session.created", { title: "s" }),
    row(2, "input.enqueued", { input_id: "i", message_id: "u", text: "question" }),
    { ...row(3, "run.started", { input_ids: ["i"] }), run_id: "r" },
    row(4, "message.part", { message_id: "assistant", kind: "reasoning", text: "中文🦀".repeat(20) }),
    row(5, "tool.state", {
      name: "read",
      call_id: "call",
      state: "completed",
      output: "visible",
      h_summary: { ignored: 1 },
    }),
    row(6, "decision.completed", { debug: "unused" }),
    row(7, "message.part", { message_id: "assistant", kind: "reasoning", text: "中文🦀".repeat(20) }),
    row(8, "message.part", { message_id: "assistant", kind: "text", text }),
    { ...row(9, "message.finalized", final), run_id: "r" },
    row(10, "job.changed", { job_id: "foreground", state: "running", background: false }),
    row(11, "job.changed", { ...lease, hidden: "ignored" }),
    row(12, "job.changed", { ...done, hidden: "ignored" }),
    row(13, "usage.recorded", { cache_ttl_remaining_ms: 4200, other: 19 }),
    row(14, "context.usage", context),
    row(15, "note.recorded", { note_id: "n", kind: "progress", content: "ledger note" }),
    row(16, "pin.changed", { target_kind: "message", target_id: "assistant", pinned: true }),
    row(17, "quota.updated", { quota_bucket_id: "q", provider_id: "p", label: "quota" }),
    { ...row(18, "run.finished", { status: "completed" }), run_id: "r" },
    { ...row(19, "file.change", { path: "private.txt" }), operation_id: "both" },
    { ...row(20, "context.activated", { reason: "revert" }), operation_id: "both" },
  ];
  const { reasoning: _reasoning, text: _text, ...metadata } = final;
  const compact = full.map((event) => {
    const data = (
      {
        "5": { name: "read", call_id: "call", state: "completed", output: "visible" },
        "6": {},
        "9": { ...metadata, baseline_from_parts: { reasoning: "4", text: "8" } },
        "10": {},
        "11": lease,
        "12": done,
        "13": { cache_ttl_remaining_ms: 4200 },
        "19": {},
      } as Record<string, Record<string, unknown>>
    )[event.seq];
    return data ? { ...event, data } : event;
  });
  const run = (timeline: DurableEvent[]) => {
    const assembler = new BaselineAssembler();
    const cut = { subscription_key: "s", cut_gseq: "20", live_blocks: [] };
    assembler.pushChunk({
      ...cut,
      chunk_index: "0",
      complete: false,
      timeline: timeline.slice(0, 5),
      baseline_checkpoint: "cp",
    });
    assert.equal(assembler.retainCheckpoint(), "cp");
    assembler.pushChunk({ ...cut, chunk_index: "1", complete: true, timeline: timeline.slice(5) });
    assembler.markSynced("s", "20");
    const baseline = assembler.commit();
    const state = reduceState(createInitialState(), { type: "baseline.commit", baseline, logEpoch: "epoch" });
    const session = state.sessions["sess-1"];
    const panel = backgroundJobsFromEvents(session.events).map(
      ({ job_id, kind, state, command_summary, output_summary }) => ({
        job_id,
        kind,
        state,
        command_summary,
        output_summary,
      }),
    );
    return {
      messages: session.messages,
      lastSeq: session.lastSeq,
      lastGseq: session.lastEventGseq,
      ledger: session.ledgerNotes,
      pins: session.pinnedItems,
      quota: state.quotaBuckets,
      ttl: state.cacheTtlRemainingMs,
      context: session.contextUsage,
      undo: undoableRevert(session.events),
      panel,
      flow: turnFlow(getSessionTimelineProjection(session.events).byAnchor.get("u") ?? []),
      usage: getSessionTimelineProjection(session.events).turnUsages,
    };
  };
  const reference = run(full);
  assert.equal(reference.messages.find((m) => m.message_id === "assistant")?.reasoning, reasoning);
  assert.equal(reference.panel[0]?.output_summary, "result");
  assert.equal(reference.undo, false);
  assert.deepEqual(run(compact), reference);
});
