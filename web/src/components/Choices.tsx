import { For, type JSX } from "solid-js";

const STEPS: Record<string, number> = { ArrowLeft: -1, ArrowUp: -1, ArrowRight: 1, ArrowDown: 1 };

type ButtonAttributes = JSX.ButtonHTMLAttributes<HTMLButtonElement> & { [data: `data-${string}`]: string };

interface ChoiceProps<T extends string> {
  label: string;
  class: string;
  /** Class of every button, and of the one that is on. */
  optionClass?: string;
  onClass?: string;
  options: readonly T[];
  value: T | undefined;
  onChange: (value: T) => void;
  disabled?: (value: T) => boolean;
  /** Arrow keys only move the focus: for choices that change something on the server. */
  manual?: boolean;
  attrs?: (value: T) => ButtonAttributes;
  children: (value: T) => JSX.Element;
}

/** What both rows share: Tab reaches the row once, the arrow keys move inside it. */
function createRow<T extends string>(props: ChoiceProps<T>) {
  const isOn = (value: T) => value === props.value;
  /** Where Tab enters: the button that is on, or the first one when that one cannot be used. */
  const entry = () => {
    const usable = props.options.filter((value) => !props.disabled?.(value));
    return usable.find(isOn) ?? usable[0];
  };
  const onKeyDown = (event: KeyboardEvent & { currentTarget: HTMLElement }) => {
    if (event.ctrlKey || event.altKey || event.metaKey) return;
    const buttons = [...event.currentTarget.querySelectorAll<HTMLButtonElement>("button:not(:disabled)")];
    const at = buttons.indexOf(document.activeElement as HTMLButtonElement);
    const step = STEPS[event.key];
    const next =
      event.key === "Home"
        ? buttons[0]
        : event.key === "End"
          ? buttons.at(-1)
          : step && buttons.at((at + step) % buttons.length);
    if (!next) return;
    event.preventDefault();
    next.focus();
    if (!props.manual) next.click();
  };
  const button = (value: T): ButtonAttributes => ({
    tabIndex: value === entry() ? 0 : -1,
    class: [props.optionClass, isOn(value) && (props.onClass ?? "on")].filter(Boolean).join(" "),
    disabled: props.disabled?.(value),
    onClick: () => props.onChange(value),
    ...props.attrs?.(value),
  });
  return { isOn, onKeyDown, button };
}

/** A row of buttons that choose one value. */
export function Choices<T extends string>(props: ChoiceProps<T>) {
  const row = createRow(props);
  return (
    <div class={props.class} role="radiogroup" aria-label={props.label} onKeyDown={row.onKeyDown}>
      <For each={props.options}>
        {(value) => (
          <button type="button" role="radio" aria-checked={row.isOn(value)} {...row.button(value)}>
            {props.children(value)}
          </button>
        )}
      </For>
    </div>
  );
}

/** A row of buttons that choose what is shown below them. */
export function Tabs<T extends string>(props: ChoiceProps<T>) {
  const row = createRow(props);
  return (
    <div class={props.class} role="tablist" aria-label={props.label} onKeyDown={row.onKeyDown}>
      <For each={props.options}>
        {(value) => (
          <button type="button" role="tab" aria-selected={row.isOn(value)} {...row.button(value)}>
            {props.children(value)}
          </button>
        )}
      </For>
    </div>
  );
}
