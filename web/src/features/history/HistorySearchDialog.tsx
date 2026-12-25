import { createSignal, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { t } from "../../i18n/translate.ts";
import type { HistorySearchHit } from "../../rpc/wire.ts";
import { createHistorySearch } from "./createHistorySearch.ts";
import { createMessageReader } from "./createMessageReader.ts";
import { HistoryMessage } from "./HistoryMessage.tsx";
import { SearchForm } from "./SearchForm.tsx";
import { SearchResults } from "./SearchResults.tsx";
import type { HistoryClient, HistoryTarget, ScopedHit } from "./searchQuery.ts";

export function HistorySearchDialog(props: {
  sessionId: string;
  /** The loaded directory. With one session or none there is no choice where to search. */
  sessions?: HistoryTarget[];
  client: HistoryClient;
  /** Scrolls the conversation to the message. False: it is not there, so the dialog shows it. */
  onJump: (hit: HistorySearchHit) => boolean;
  onClose: () => void;
}) {
  // It outlives the form, which goes while a message is read.
  const [text, setText] = createSignal("");
  const search = createHistorySearch({
    sessionId: () => props.sessionId,
    sessions: () => props.sessions ?? [],
    client: () => props.client,
  });
  const reader = createMessageReader(() => props.client);
  const openHit = (hit: ScopedHit) => {
    if (hit.target.session_id !== props.sessionId || hit.archived || !props.onJump(hit)) void reader.open(hit);
  };
  return (
    <Dialog
      title={
        reader.hit()
          ? t("Old messages · read only")
          : search.cross()
            ? t("Search all sessions")
            : t("Search this session")
      }
      wide
      onClose={props.onClose}
      footer={
        <button type="button" class="btn-secondary" onClick={props.onClose}>
          {t("Close")}
        </button>
      }
    >
      <Show
        when={reader.hit()}
        fallback={
          <div class="history-search">
            <SearchForm search={search} text={text()} onText={setText} sessionCount={props.sessions?.length ?? 0} />
            <SearchResults search={search} onOpen={openHit} />
          </div>
        }
      >
        {(hit) => <HistoryMessage hit={hit()} reader={reader} withSession={search.cross()} />}
      </Show>
    </Dialog>
  );
}
