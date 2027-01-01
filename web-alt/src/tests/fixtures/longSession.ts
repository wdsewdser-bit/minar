import type { DurableEvent } from "../../protocol/types.ts";

/**
 * The events of a session that was open for hours. In every step the model thinks, calls a tool and writes a sentence;
 * every third turn starts a subagent and gets a warning. The last turn is still writing.
 */
export function longSession(turns = 12, steps = 8, partsPerStep = 40): { id: string; events: DurableEvent[] } {
  const id = "ses_long";
  const events: DurableEvent[] = [];
  const add = (type: string, data: Record<string, unknown>, run_id?: string) => {
    const seq = String(events.length + 1);
    const at_ms = 1_700_000_000_000 + events.length * 250;
    events.push({ event_id: `evt_${seq}`, stream_id: id, seq, gseq: seq, type, event_version: 1, at_ms, run_id, data });
  };
  const quota = (used_percent: number) => ({ id: "five_hour", status: "ok", used_percent });

  for (let turn = 1; turn <= turns; turn++) {
    const run = `${id}-run-${turn}`;
    const input_id = `input_${turn}`;
    const message_id = `msg_${run}`;
    add("input.enqueued", {
      input_id,
      message_id: `msg_question_${turn}`,
      requested_delivery: "queue",
      text: `Question ${turn}`,
    });
    add("run.quota.started", { status: "ok", windows: [quota(turn)] }, run);
    add("run.started", { run_id: run, input_ids: [input_id], model: "a-model", tier: "high", thinking: "high" }, run);
    for (let step = 1; step <= steps; step++) {
      const part = (kind: string, text: string) =>
        add("message.part", { kind, text, message_id, step_id: `${run}-step-${step}` }, run);
      for (let n = 1; n < partsPerStep; n++) part("reasoning", `Thought ${n} of step ${step}. `);
      if (turn === turns && step === steps) break;
      const call = { call_id: `call_${turn}_${step}`, name: "run_code", effect_class: "exec" };
      const job = { job_id: `job_${turn}_${step}`, kind: "run_code", session_id: id, output_refs: [] };
      add("tool.state", { ...call, state: "running", command_summary: `step ${step}` });
      add("job.changed", { ...job, state: "running" });
      add("job.changed", { ...job, state: "succeeded" });
      add("tool.state", { ...call, state: "completed", output: `output ${step}` });
      part("text", `Step ${step} is done. `);
      add("context.usage", { context_tokens: 1000 * step, context_window: 200_000, used_percent: step / 2 }, run);
    }
    if (turn === turns) break;
    if (turn % 3 === 0) {
      const child = { call_id: `child_call_${turn}`, child_id: `${id}-subagent-${turn}`, background: true };
      add("subagent.started", { ...child, state: "running", task_summary: `task ${turn}` }, run);
      add("subagent.completed", { ...child, state: "completed", summary: `answer ${turn}` }, run);
      add("provider.warning", { code: "TRANSPORT_RETRY", message: `warning ${turn}` }, run);
    }
    add("message.finalized", { message_id, role: "assistant", finish: "stop", complete: true, text: "Done." }, run);
    const input = { input_tokens: 1000, cache_read_tokens: 900, cache_write_tokens: 50, uncached_input_tokens: 50 };
    add(
      "run.finished",
      { run_id: run, status: "succeeded", usage: { ...input, cache_hit_rate: 0.9, output_tokens: 10 } },
      run,
    );
  }
  return { id, events };
}
