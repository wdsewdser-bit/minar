import { For, Show } from "solid-js";
import { t } from "../i18n/translate.ts";
import { Icon } from "./Icon.tsx";
import { type Placement, Popover } from "./Popover.tsx";

export interface SelectOption {
  value: string;
  label: string;
  /** Secondary text, beside or below the option. */
  hint?: string;
  disabled?: boolean;
  /** Group heading for adjacent options. */
  group?: string;
}

/** A listbox in place of the native select, which ignores the theme. The options exist only while it is open. */
export function Select(props: {
  value: string;
  options: SelectOption[];
  onChange: (value: string) => void;
  ariaLabel: string;
  placeholder?: string;
  disabled?: boolean;
  class?: string;
  /** Small key label inside the trigger. */
  prefix?: string;
  width?: number;
  placement?: Placement;
  title?: string;
}) {
  const current = () => props.options.find((o) => o.value === props.value);
  const shown = () => current()?.label ?? props.placeholder ?? t("Choose…");
  const groups = () => {
    const out: Array<{ name?: string; items: SelectOption[] }> = [];
    for (const o of props.options) {
      const last = out.at(-1);
      if (last && last.name === o.group) last.items.push(o);
      else out.push({ name: o.group, items: [o] });
    }
    return out;
  };
  return (
    <Popover
      role="listbox"
      ariaLabel={props.ariaLabel}
      value={shown()}
      title={props.title ?? current()?.hint ?? props.ariaLabel}
      triggerClass={`select-trigger ${props.class ?? ""}`}
      panelClass="select-panel"
      placement={props.placement ?? "bottom-start"}
      width={props.width ?? 260}
      disabled={props.disabled}
      focusSelector="[aria-selected=true]"
      label={
        <>
          <Show when={props.prefix}>
            <span class="select-k">{props.prefix}</span>
          </Show>
          <span class="select-v truncate">{shown()}</span>
          <Icon name="down" size={13} class="select-caret" />
        </>
      }
    >
      {(close) => (
        <div class="menu" role="listbox" aria-label={props.ariaLabel}>
          <For each={groups()}>
            {(g) => (
              <>
                <Show when={g.name}>
                  <div class="select-group">{g.name}</div>
                </Show>
                <For each={g.items}>
                  {(o) => (
                    <button
                      type="button"
                      role="option"
                      class={o.value === props.value ? "menu-item select-option on" : "menu-item select-option"}
                      aria-selected={o.value === props.value}
                      disabled={o.disabled}
                      title={o.hint}
                      data-value={o.value}
                      onClick={() => {
                        close();
                        if (o.value !== props.value) props.onChange(o.value);
                      }}
                    >
                      <span class="select-label">{o.label}</span>
                      <Show when={o.hint}>
                        <small class="menu-hint">{o.hint}</small>
                      </Show>
                      <Show when={o.value === props.value}>
                        <Icon name="check" size={14} class="select-check" />
                      </Show>
                    </button>
                  )}
                </For>
              </>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}
