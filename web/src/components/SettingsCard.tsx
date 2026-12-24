import { children, createUniqueId, type JSX, Show } from "solid-js";
import { NumberField } from "./NumberField.tsx";

/** One card of the settings page: heading, one line of explanation, then the content. */
export function SettingsCard(props: {
  title: string;
  sub: JSX.Element;
  /** Status or buttons right of the heading. */
  aside?: JSX.Element;
  /** The content brings its own headings and groups. */
  embed?: boolean;
  "aria-label"?: string;
  children?: JSX.Element;
}) {
  return (
    <section class={`settings-card${props.embed ? " settings-card-embed" : ""}`} aria-label={props["aria-label"]}>
      <div class="settings-card-head">
        <div>
          <h3 class="settings-card-title">{props.title}</h3>
          <p class="settings-card-sub">{props.sub}</p>
        </div>
        {props.aside}
      </div>
      {props.children}
    </section>
  );
}

/** One setting: name and explanation on the left, the control on the right. */
export function SettingsRow(props: {
  title: JSX.Element;
  desc?: JSX.Element;
  /** The description is a name, an address or an id. */
  mono?: boolean;
  /** Warnings below the description. */
  note?: JSX.Element;
  /** The control gets a line of its own. */
  stack?: boolean;
  /** The control of a row that is its label (a click on the text goes to the control). The control must take the id. */
  field?: (id: string) => JSX.Element;
  children?: JSX.Element;
}) {
  const desc = children(() => props.desc);
  const text = (
    <div class="row-l">
      <div>{props.title}</div>
      <Show when={desc()}>
        <div class={`row-d${props.mono ? " mono" : ""}`}>{desc()}</div>
      </Show>
      {props.note}
    </div>
  );
  if (props.field) {
    const id = createUniqueId();
    return (
      <label class="row" for={id}>
        {text}
        {props.field(id)}
      </label>
    );
  }
  return (
    <div class={`row${props.stack ? " stack" : ""}`}>
      {text}
      {props.children}
    </div>
  );
}

/** A setting that is a number. */
export function NumberRow(props: {
  title: string;
  desc?: JSX.Element;
  mono?: boolean;
  /** The name for screen readers, where the title says too little on its own. */
  label?: string;
  value: number;
  min: number;
  max: number;
  step?: number;
  disabled?: boolean;
  onChange: (value: number) => void;
}) {
  return (
    <SettingsRow title={props.title} desc={props.desc} mono={props.mono}>
      <NumberField
        label={props.label ?? props.title}
        min={props.min}
        max={props.max}
        step={props.step}
        value={props.value}
        disabled={props.disabled}
        onChange={props.onChange}
      />
    </SettingsRow>
  );
}

/** A setting that is typed as text: one line, or code with a height of some `rows`. */
export function TextRow(props: {
  title: string;
  desc?: JSX.Element;
  value: string;
  placeholder?: string;
  rows?: number;
  disabled?: boolean;
  onInput: (text: string) => void;
}) {
  return (
    <SettingsRow
      title={props.title}
      desc={props.desc}
      field={(id) =>
        props.rows ? (
          <textarea
            id={id}
            class="code-input"
            rows={props.rows}
            value={props.value}
            disabled={props.disabled}
            onInput={(e) => props.onInput(e.currentTarget.value)}
          />
        ) : (
          <input
            id={id}
            type="text"
            placeholder={props.placeholder}
            value={props.value}
            disabled={props.disabled}
            onInput={(e) => props.onInput(e.currentTarget.value)}
          />
        )
      }
    />
  );
}
