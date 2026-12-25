import { createSignal } from "solid-js";

/** An on/off switch. While `onChange` saves, it shows what was asked for; then it shows what is true, so it moves back when nothing was saved. */
export function Toggle(props: {
  checked: boolean;
  onChange: (on: boolean) => unknown;
  label: string;
  disabled?: boolean;
}) {
  const [asked, setAsked] = createSignal<boolean>();
  const on = () => asked() ?? props.checked;
  const change = async () => {
    if (asked() !== undefined) return;
    const next = !on();
    setAsked(next);
    try {
      await props.onChange(next);
    } finally {
      setAsked(undefined);
    }
  };
  return (
    <button
      type="button"
      role="switch"
      class="switch"
      aria-checked={on()}
      aria-label={props.label}
      title={props.label}
      disabled={props.disabled}
      onClick={() => void change()}
    />
  );
}
