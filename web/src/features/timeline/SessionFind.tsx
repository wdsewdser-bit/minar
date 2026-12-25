import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import type { DurableEvent, LiveBlock, TimelineMessage } from "../../types.ts";
import { turnFlow } from "./turnFlow.ts";
import { revealMessage } from "./WindowSlot.tsx";

interface FindRow {
  slot: string;
  part?: string;
  text: string;
}

/** Index the displayed bodies, not the DOM or the duplicate final-message footers. */
export function loadedMessageRows(
  ids: string[],
  messages: Map<string, TimelineMessage>,
  footers: Set<string>,
  turns: Map<string, DurableEvent[]>,
  live: Map<string, LiveBlock>,
): FindRow[] {
  const rows: FindRow[] = [];
  for (const slot of ids) {
    const text = messages.get(slot)?.text;
    if (text && !footers.has(slot)) rows.push({ slot, text });
    const events = turns.get(slot);
    if (!events?.some((e) => e.type === "message.part")) continue;
    for (const segment of turnFlow(events)) {
      if (segment.kind === "text") rows.push({ slot, part: segment.key, text: segment.text });
    }
  }
  for (const [slot, block] of live) if (block.text) rows.push({ slot, text: block.text });
  return rows;
}

export function SessionFind(props: { rows: FindRow[]; close: () => void }) {
  let bar!: HTMLDivElement;
  const [query, setQuery] = createSignal("");
  const [index, setIndex] = createSignal(0);
  const rows = createMemo(() => props.rows);
  const hits = createMemo(() => {
    const q = query().trim().toLowerCase();
    return q ? rows().filter((row) => row.text.toLowerCase().includes(q)) : [];
  });
  const current = () => Math.min(index(), hits().length - 1);
  const move = (by: number) => {
    const n = hits().length;
    if (n) setIndex((current() + by + n) % n);
  };
  const selected = createMemo(() => hits()[current()], undefined, {
    equals: (a, b) => a?.slot === b?.slot && a?.part === b?.part,
  });
  createEffect(() => {
    const hit = selected();
    if (!hit) return;
    let target: HTMLElement | null = null;
    const frame = requestAnimationFrame(() => {
      const root = bar.closest(".timeline-content");
      if (!root) return;
      const message = revealMessage(root, hit.slot);
      if (!message) return;
      target = hit.part
        ? (message.closest(".msg-slot")?.querySelector<HTMLElement>(`[data-flow-part="${CSS.escape(hit.part)}"]`) ??
          message)
        : message;
      const fold = target.querySelector<HTMLDetailsElement>("details.tool-result, details.raw");
      if (fold) fold.open = true;
      target.classList.add("history-jump-focus");
      target.scrollIntoView({ block: "center" });
    });
    onCleanup(() => {
      cancelAnimationFrame(frame);
      target?.classList.remove("history-jump-focus");
    });
  });
  return (
    <div
      class="session-find"
      ref={bar}
      role="search"
      aria-label="会话内查找"
      onKeyDown={(e) => {
        if (e.isComposing) return;
        if (e.key === "Escape") {
          e.preventDefault();
          props.close();
        }
        if (e.key === "Enter" && e.target instanceof HTMLInputElement) {
          e.preventDefault();
          move(e.shiftKey ? -1 : 1);
        }
      }}
    >
      <input
        aria-label="查找已加载的消息"
        placeholder="查找已加载的消息"
        onInput={(e) => {
          setIndex(0);
          setQuery(e.currentTarget.value);
        }}
      />
      <span role="status">
        {current() + 1}/{hits().length}
      </span>
      <button type="button" class="icon-btn" aria-label="上一个" disabled={!hits().length} onClick={() => move(-1)}>
        ↑
      </button>
      <button type="button" class="icon-btn" aria-label="下一个" disabled={!hits().length} onClick={() => move(1)}>
        ↓
      </button>
      <button type="button" class="icon-btn" aria-label="关闭查找" onClick={props.close}>
        ×
      </button>
    </div>
  );
}
