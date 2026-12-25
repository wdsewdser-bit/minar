import { Show } from "solid-js";
import { stateLabel } from "../../lib/labels.ts";

export function StateBadge(props: { state: string; spin?: boolean }) {
  return (
    <span class={`subagent-badge state-${props.state}`}>
      <Show when={props.spin ?? props.state === "running"}>
        <span class="spinner sm" aria-hidden="true" />
      </Show>
      <span>{stateLabel(props.state)}</span>
    </span>
  );
}
