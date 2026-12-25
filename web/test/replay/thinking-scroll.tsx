import { render } from "solid-js/web";
import { createAppStore } from "../../src/state/store.ts";
import type { DurableEvent, LiveBlock } from "../../src/types.ts";
import { ReplayTimeline } from "./ReplayTimeline.tsx";
import "../../src/styles/index.css";

const frame = () => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve())));
const sampleText = (tag: string) =>
  Array.from({ length: 120 }, (_, i) => tag + " line " + i + " abcdefghijklmnopqrstuvwxyz").join("\n");
Object.assign(window, {
  replayTurnClocks: () => {
    const store = createAppStore();
    let seq = 0;
    const send = (turn: number, type: string, data: Record<string, unknown>) => {
      const id = String(++seq);
      store.dispatch({
        type: "event.received",
        event: {
          event_id: id,
          seq: id,
          gseq: id,
          stream_id: "clock",
          type,
          data,
          at_ms: seq,
          event_version: 1,
          run_id: "run-" + turn,
        },
      });
    };
    // Stay inside SLOT_INITIAL_TAIL (24) so every turn is rendered; the point is that finished turns run no clock.
    // The clock belongs to the steps of a reply, so every turn has one.
    for (let i = 0; i <= 20; i++) {
      send(i, "input.enqueued", { input_id: "i" + i, message_id: "m" + i, text: "turn " + i });
      send(i, "run.started", { input_ids: ["i" + i] });
      send(i, "message.part", { message_id: "a" + i, kind: "text", text: "answer " + i });
      if (i < 20) send(i, "run.finished", { status: "succeeded" });
    }
    const clocks = new Set<number>();
    const start = window.setInterval,
      stop = window.clearInterval;
    window.setInterval = ((fn: TimerHandler, ms?: number, ...args: unknown[]) => {
      const id = start(fn, ms, ...args);
      if (ms === 500) clocks.add(id);
      return id;
    }) as typeof window.setInterval;
    window.clearInterval = (id) => {
      if (id !== undefined) clocks.delete(Number(id));
      stop(id);
    };
    try {
      const dispose = render(
        () => <ReplayTimeline session={store.state().sessions.clock} />,
        document.querySelector("#root")!,
      );
      try {
        const turns = document.querySelectorAll(".msg-user").length;
        const running = clocks.size;
        send(20, "run.finished", { status: "succeeded" });
        return { turns, running, idle: clocks.size };
      } finally {
        dispose();
      }
    } finally {
      window.setInterval = start;
      window.clearInterval = stop;
    }
  },
  replayThinkingScroll: async () => {
    const store = createAppStore();
    let counter = 0;
    const record = (sid: string, seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
      event_id: String(++counter),
      gseq: String(counter),
      seq: String(seq),
      stream_id: sid,
      run_id: "run-" + sid,
      event_version: 1,
      at_ms: counter,
      type,
      data,
    });
    const send = (evt: DurableEvent) => store.dispatch({ type: "event.received", event: evt });
    const part = (seq: number, text: string, step: string) =>
      record("durable", seq, "message.part", { message_id: "answer", kind: "reasoning", text, step_id: step });
    const start = (sid: string) => {
      const initial = [
        record(sid, 1, "input.enqueued", { input_id: "input-" + sid, message_id: "user-" + sid, text: "question" }),
        record(sid, 2, "run.started", { input_ids: ["input-" + sid] }),
      ];
      initial.forEach(send);
      store.dispatch({ type: "session.select", sessionId: sid });
      return initial;
    };
    const block = (sid: string, messageId: string, reasoning: string, rev: string): LiveBlock => ({
      session_id: sid,
      message_id: messageId,
      reasoning,
      text: "",
      role: "assistant",
      rev,
    });
    const snapshot = (liveBlock: LiveBlock) => store.dispatch({ type: "stream.snapshot", block: liveBlock });
    const fold = (tag: string) => {
      const found = [...document.querySelectorAll<HTMLDetailsElement>(".thinking-fold")].find((d) =>
        d.querySelector("summary .s")?.textContent?.includes(tag),
      );
      if (!found) throw new Error("Missing fold: " + tag);
      return found;
    };
    const find = (tag: string) => {
      const pre = fold(tag).querySelector<HTMLPreElement>(":scope > pre");
      if (!pre) throw new Error("Closed fold: " + tag);
      return pre;
    };
    const scroll = async (tag: string, top: number) => {
      if (!fold(tag).open) fold(tag).querySelector("summary")!.click();
      await frame();
      const pre = find(tag);
      pre.scrollTop = top;
      await frame();
      return pre;
    };
    const mark = (tag: string, original: HTMLPreElement) => {
      const pre = find(tag);
      return {
        top: pre.scrollTop,
        open: (pre.parentElement as HTMLDetailsElement).open,
        samePre: pre === original,
        sameDetails: pre.parentElement === original.parentElement,
        length: pre.textContent!.length,
      };
    };
    const initial = start("durable");
    const dispose = render(
      () => <ReplayTimeline session={store.state().sessions[store.state().activeSessionId!]} />,
      document.querySelector("#root")!,
    );
    try {
      const first = sampleText("first");
      const second = sampleText("second");
      snapshot(block("durable", "answer", first, "1"));
      const livePre = await scroll("first", 430);
      const report = [{ step: "before handoff", marks: [mark("first", livePre)] }];
      const firstPart = part(10, first + "\nmore first", "request-1");
      send(firstPart);
      await frame();
      report.push({ step: "first durable part", marks: [mark("first", livePre)] });
      const firstPre = find("first");
      const firstTool = record("durable", 15, "tool.state", { call_id: "read1", name: "read", state: "completed" });
      const secondPart = part(20, second, "request-2");
      send(firstTool);
      send(secondPart);
      const secondPre = await scroll("second", 275);
      const marks = () => [mark("first", firstPre), mark("second", secondPre)];
      report.push({ step: "next request", marks: marks() });
      const missedReasoning = part(6, "earlier reasoning", "request-0");
      const missedTool = record("durable", 7, "tool.state", { call_id: "read0", name: "read", state: "completed" });
      const lateTool = record("durable", 18, "tool.state", { call_id: "read2", name: "read", state: "completed" });
      const extraPart = part(21, "\nmore second", "request-2");
      store.dispatch({
        type: "baseline.commit",
        logEpoch: "replay",
        baseline: {
          // Reconnect sends an authoritative baseline, including previously seen events.
          subscriptionKey: "replay",
          cutGseq: extraPart.gseq,
          sessionIds: ["durable"],
          timeline: [...initial, missedReasoning, missedTool, firstPart, firstTool, lateTool, secondPart, extraPart],
          liveBlocks: [block("durable", "answer", first + second, "2")],
        },
      });
      await frame();
      report.push({ step: "resync with earlier tool", marks: marks() });
      send(
        record("durable", 30, "message.finalized", {
          message_id: "answer",
          role: "assistant",
          text: "done",
          reasoning: first + second,
        }),
      );
      send(record("durable", 31, "run.finished", { status: "succeeded" }));
      await frame();
      report.push({ step: "durable completion", marks: marks() });
      start("legacy");
      const legacy = sampleText("legacy");
      snapshot(block("legacy", "legacy-answer", legacy, "1"));
      const legacyPre = await scroll("legacy", 430);
      report.push({ step: "before legacy completion", marks: [mark("legacy", legacyPre)] });
      send(
        record("legacy", 10, "message.finalized", {
          message_id: "legacy-answer",
          role: "assistant",
          text: "done",
          reasoning: legacy,
        }),
      );
      send(record("legacy", 11, "run.finished", { status: "succeeded" }));
      await frame();
      report.push({ step: "legacy completion", marks: [mark("legacy", legacyPre)] });
      start("partial");
      const text = sampleText("partial");
      snapshot(block("partial", "partial-answer", text, "1"));
      const partialPre = await scroll("partial", 430);
      report.push({ step: "before short handoff", marks: [mark("partial", partialPre)] });
      const partialPart = (seq: number, reasoning: string) =>
        record("partial", seq, "message.part", { message_id: "partial-answer", kind: "reasoning", text: reasoning });
      send(partialPart(10, text.slice(0, 20)));
      await frame();
      report.push({ step: "short durable prefix", marks: [mark("partial", partialPre)] });
      send(partialPart(11, text.slice(20)));
      await frame();
      report.push({ step: "prefix caught up", marks: [mark("partial", partialPre)] });
      return report;
    } finally {
      dispose();
    }
  },
});
