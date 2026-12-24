import { Show } from "solid-js";
import { formatExactTime, formatTime } from "../../lib/format/time.ts";
import { showTimePref } from "../../lib/prefs.ts";

export function MessageTime(props: { at?: number }) {
  return (
    <Show when={showTimePref() && props.at}>
      <time class="msg-time" dateTime={new Date(props.at!).toISOString()} title={formatExactTime(props.at!)}>
        {formatTime(props.at!)}
      </time>
    </Show>
  );
}
