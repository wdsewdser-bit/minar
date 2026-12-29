import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { Backdrop } from "../components/Backdrop.tsx";
import { Icon } from "../components/Icon.tsx";
import { t } from "../i18n/translate.ts";
import { registerModal } from "../lib/modalStack.ts";
import type { CommandPaletteItem } from "./commands.ts";

export function CommandPalette(props: { items: CommandPaletteItem[]; onClose: () => void }) {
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

  onMount(() => {
    const modal = registerModal({
      root: () => dialogEl,
      close: props.onClose,
      initial: "input",
    });
    queueMicrotask(() => inputEl.focus());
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
    <div class="cmd-modal-bg open">
      <Backdrop onClose={props.onClose} />
      <div
        ref={dialogEl}
        class="cmd-dialog"
        role="dialog"
        aria-modal="true"
        aria-label={t("Command palette")}
        onKeyDown={onKeyDown}
      >
        <div class="cmd-top">
          <Icon name="search" size={16} class="cmd-icon" />
          <input
            ref={inputEl}
            type="text"
            aria-label={t("Search commands and sessions")}
            placeholder={t("Search commands, sessions, inspector tabs, forks or themes…")}
            value={query()}
            onInput={(e) => {
              setQuery(e.currentTarget.value);
              setCursor(0);
            }}
          />
          <span class="kbd mono">ESC</span>
        </div>
        <div ref={listEl} class="cmd-list" role="listbox" aria-label={t("List of commands")}>
          <For each={filtered()} fallback={<div class="cmd-empty">{t("No command or session matches")}</div>}>
            {(item, idx) => (
              <div role="presentation">
                <Show when={item.category !== filtered()[idx() - 1]?.category}>
                  <div class="cmd-group">{item.category}</div>
                </Show>
                <button
                  type="button"
                  role="option"
                  aria-selected={cursor() === idx()}
                  class={`cmd-item${cursor() === idx() ? " active" : ""}`}
                  onMouseMove={() => setCursor(idx())}
                  onClick={() => runItem(item)}
                >
                  <span class="cmd-item-main">
                    <span>{item.label}</span>
                  </span>
                  <Show when={item.hint}>
                    <span class="hint mono">{item.hint}</span>
                  </Show>
                </button>
              </div>
            )}
          </For>
        </div>
      </div>
    </div>
  );
}
