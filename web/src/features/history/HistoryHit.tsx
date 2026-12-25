import { Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { HistorySearchHit } from "../../rpc/wire.ts";
import { historyHitText, type ScopedHit } from "./searchQuery.ts";

/** Where a hit comes from: the session when several were searched, who wrote it, and when. */
export function HitSource(props: { hit: ScopedHit; withSession: boolean }) {
  return (
    <>
      {props.withSession && (props.hit.target.title || t("Untitled session")) + " · "}
      {props.hit.role === "user" ? t("You") : t("Assistant")} · {formatTime(props.hit.at_ms)}
    </>
  );
}

export function HitSnippet(props: { hit: HistorySearchHit }) {
  const parts = () => historyHitText(props.hit);
  return (
    <span class="history-snippet">
      {parts()[0]}
      <Show when={parts()[1]}>
        <mark>{parts()[1]}</mark>
      </Show>
      {parts()[2]}
    </span>
  );
}
