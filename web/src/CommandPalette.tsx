import { createEffect, createMemo, createSignal, For, onCleanup, Show } from "solid-js";
import { registerModal } from "./modalStack.ts";
import { Icon } from "./ui.tsx";
import type { CommandPaletteItem } from "./workbenchTypes.ts";

export function CommandPalette(props: { open: boolean; items: CommandPaletteItem[]; onClose: () => void }) {
  const [query, setQuery] = createSignal("");
  const [cursor, setCursor] = createSignal(0);
  let dialogEl!: HTMLDivElement;
  let inputEl!: HTMLInputElement;
  let listEl!: HTMLDivElement;

  const filtered = createMemo(() => {
    const q = query().trim().toLowerCase();
    if (!q) return props.items;
    return props.items.filter((item) => {
      const hay = `${item.label} ${item.hint ?? ""} ${item.category} ${item.keywords ?? ""}`.toLowerCase();
      return q.split(/\s+/).every((part) => hay.includes(part));
    });
  });

  createEffect(() => {
    if (!props.open) return;
    setQuery("");
    setCursor(0);
    const modal = registerModal({
      root: () => dialogEl,
      close: props.onClose,
      initial: "input",
    });
    queueMicrotask(() => inputEl?.focus());
    onCleanup(modal.dispose);
  });

  createEffect(() => {
    const len = filtered().length;
    if (cursor() >= len) setCursor(Math.max(0, len - 1));
  });

  const runItem = (item: CommandPaletteItem | undefined) => {
    if (!item) return;
    props.onClose();
    item.onSelect();
  };

  const move = (step: number) => {
    const len = filtered().length;
    if (!len) return;
    setCursor((c) => (c + step + len) % len);
    listEl.children[cursor()]?.scrollIntoView({ block: "nearest" });
  };

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.isComposing) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      move(1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      move(-1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      runItem(filtered()[cursor()]);
    } else if (e.key === "Escape") {
      e.preventDefault();
      props.onClose();
    }
  };

  return (
    <Show when={props.open}>
      <div
        class="cmd-modal-bg open"
        onClick={(e) => {
          if (e.target === e.currentTarget) props.onClose();
        }}
      >
        <div
          ref={dialogEl}
          class="cmd-dialog"
          role="dialog"
          aria-modal="true"
          aria-label="全局命令面板"
          onKeyDown={onKeyDown}
        >
          <div class="cmd-top">
            <Icon name="search" size={16} class="cmd-icon" />
            <input
              ref={inputEl}
              type="text"
              aria-label="搜索命令或会话"
              placeholder="搜索命令、切换会话、检查器视图、Fork 分支或切主题…"
              value={query()}
              onInput={(e) => {
                setQuery(e.currentTarget.value);
                setCursor(0);
              }}
            />
            <span class="kbd mono">ESC</span>
          </div>
          <div ref={listEl} class="cmd-list" role="listbox" aria-label="命令列表">
            <For each={filtered()} fallback={<div class="cmd-empty">没有匹配的命令或会话</div>}>
              {(item, idx) => (
                <button
                  type="button"
                  role="option"
                  aria-selected={cursor() === idx()}
                  class={`cmd-item${cursor() === idx() ? " active" : ""}`}
                  onMouseMove={() => setCursor(idx())}
                  onClick={() => runItem(item)}
                >
                  <span class="cmd-item-main">
                    <span class="cmd-cat">{item.category}</span>
                    <span>{item.label}</span>
                  </span>
                  <Show when={item.hint}>
                    <span class="hint mono">{item.hint}</span>
                  </Show>
                </button>
              )}
            </For>
          </div>
        </div>
      </div>
    </Show>
  );
}
