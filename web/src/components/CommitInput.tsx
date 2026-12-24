/** A text field that is read when it is left or on Enter; until then its text belongs to the user. */
export function CommitInput(props: {
  class: string;
  label: string;
  title?: string;
  placeholder?: string;
  value: string | number;
  disabled?: boolean;
  onCommit: (text: string) => void;
}) {
  return (
    <input
      class={props.class}
      type="text"
      aria-label={props.label}
      title={props.title}
      placeholder={props.placeholder}
      value={props.value}
      disabled={props.disabled}
      onBlur={(event) => props.onCommit(event.currentTarget.value)}
      onKeyDown={(event) => {
        if (event.key !== "Enter") return;
        event.preventDefault();
        props.onCommit(event.currentTarget.value);
      }}
    />
  );
}
