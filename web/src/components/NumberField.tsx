import { createEffect, on, untrack } from "solid-js";

/**
 * A number input whose text belongs to the user while it is edited. Writing the stored number back on every key would
 * turn an unfinished "0." into 0 and move the cursor, so finished numbers inside the range are reported at once and
 * everything else is settled when the field is left: too small or too large becomes the limit, no number restores the
 * stored one. A whole-number `step` (the default) also means whole numbers only.
 */
export function NumberField(props: {
  id?: string;
  label?: string;
  value: number;
  onChange: (value: number) => void;
  min: number;
  max: number;
  step?: number;
  disabled?: boolean;
}) {
  let input!: HTMLInputElement;
  let editing = false;
  const fit = (value: number) =>
    Math.min(props.max, Math.max(props.min, Number.isInteger(props.step ?? 1) ? Math.round(value) : value));
  // Browsers report "" for unfinished text such as "-" or "0.".
  const typed = () => (input.value === "" ? Number.NaN : Number(input.value));
  const show = () => {
    input.value = String(props.value);
  };
  const report = (value: number) => {
    if (value !== props.value) props.onChange(value);
  };
  const settle = () => {
    const value = typed();
    if (!Number.isNaN(value)) report(fit(value));
    show();
  };
  createEffect(
    on(
      () => props.value,
      () => {
        if (!editing) show();
      },
      { defer: true },
    ),
  );
  return (
    <input
      ref={input}
      id={props.id}
      class="num"
      type="number"
      aria-label={props.label}
      min={props.min}
      max={props.max}
      step={props.step}
      value={untrack(() => props.value)}
      disabled={props.disabled}
      onInput={() => {
        editing = true;
        const value = typed();
        if (value === fit(value)) report(value);
      }}
      onKeyDown={(e) => {
        if (e.key === "Enter") settle();
      }}
      onBlur={() => {
        editing = false;
        settle();
      }}
    />
  );
}
