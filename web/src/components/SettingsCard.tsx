import { children, createUniqueId, type JSX, Show } from "solid-js";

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
    <section class={`sv2-card${props.embed ? " sv2-card-embed" : ""}`} aria-label={props["aria-label"]}>
      <div class="sv2-card-head">
        <div>
          <h3 class="sv2-card-title">{props.title}</h3>
          <p class="sv2-card-sub">{props.sub}</p>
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
