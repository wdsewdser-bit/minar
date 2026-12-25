import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import type { MessageReader } from "./createMessageReader.ts";
import { HitSnippet, HitSource } from "./HistoryHit.tsx";
import type { ScopedHit } from "./searchQuery.ts";

/** One old message for reading only: it is in another session, or no longer in this conversation. */
export function HistoryMessage(props: { hit: ScopedHit; reader: MessageReader; withSession: boolean }) {
  return (
    <>
      <button type="button" class="btn-link history-back" onClick={() => props.reader.close()}>
        <Icon name="back" size={14} />
        {t("Back to the results")}
      </button>
      <p class="muted">
        <HitSource hit={props.hit} withSession={props.withSession} /> · #{props.hit.seq}
        <Show when={props.hit.archived}>{t(" · folded or undone, the model does not see it any more")}</Show>
      </p>
      <HitSnippet hit={props.hit} />
      <Show when={props.reader.body()}>{(page) => <pre class="history-body">{page().text}</pre>}</Show>
      <Show when={props.reader.busy()}>
        <p role="status">{t("Reading the message…")}</p>
      </Show>
      <Show when={props.reader.error()}>
        <p class="warn-text" role="alert">
          {props.reader.error()}
        </p>
        <button class="btn-secondary" type="button" onClick={() => void props.reader.readOn()}>
          {t("Try again")}
        </button>
      </Show>
      <Show when={!props.reader.busy() && !props.reader.error() && props.reader.body()?.next_offset != null}>
        <button class="btn-secondary" type="button" onClick={() => void props.reader.readOn()}>
          {t("Read on")}
        </button>
      </Show>
    </>
  );
}
