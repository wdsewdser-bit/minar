import { createContext, createEffect, createMemo, createSignal, For, on, onCleanup, Show, useContext } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { citations, type EvidenceView, evidenceViewer, type ReadEvidence } from "./ledgerEvidence.ts";
import type { LedgerRecord } from "./ledgerView.ts";

// Only the main ledger supplies a reader. The shared child tab keeps plain citations.
export const EvidenceReader = createContext<() => { sessionId: string; read: ReadEvidence } | undefined>();

export function Evidence(props: { record: LedgerRecord }) {
  const context = useContext(EvidenceReader);
  const refs = createMemo(() => citations(props.record));
  const [current, setCurrent] = createSignal<EvidenceView>();
  const viewer = evidenceViewer(setCurrent);
  const scope = createMemo(() => JSON.stringify([context?.()?.sessionId, props.record.noteId, refs()]));
  createEffect(on(scope, viewer.close));
  onCleanup(viewer.close);
  const toggle = (seq: string) => {
    if (current()?.seq === seq) return viewer.close();
    const reader = context?.();
    const note = props.record.noteId;
    if (reader && note) void viewer.open(reader.read, { session_id: reader.sessionId, note_id: note, seq });
  };
  return (
    <Show when={refs().length}>
      <span class="lg-citations">
        {t("Evidence")}
        <For each={refs()}>
          {(ref) => (
            <Show when={ref.readable && context?.()} fallback={<span>#{ref.seq}</span>}>
              <button
                type="button"
                class="btn-link"
                aria-label={t("Show evidence #{seq}", { seq: ref.seq })}
                aria-expanded={current()?.seq === ref.seq}
                onClick={() => toggle(ref.seq)}
              >
                #{ref.seq}
              </button>
            </Show>
          )}
        </For>
      </span>
      <Show when={current()}>
        {(view) => (
          <div class="lg-source" role="status" aria-busy={!!view().loading}>
            <div class="lg-meta">
              <b>
                #{view().seq} · {view().title}
              </b>
              <span class="spacer" />
              <button type="button" class="btn-ghost btn-sm" onClick={viewer.close}>
                {t("Hide")}
              </button>
            </div>
            <Show when={view().meta}>
              <span>{view().meta}</span>
            </Show>
            <Show when={view().text}>
              <p>{view().text}</p>
            </Show>
          </div>
        )}
      </Show>
    </Show>
  );
}
