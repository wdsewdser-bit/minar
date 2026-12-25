import { createMemo, createSignal, For, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { count, t } from "../../i18n/translate.ts";
import type { PinnedItem, SessionView } from "../../types.ts";
import type { TowerSnapshot } from "./createLedger.ts";
import { EvidenceReader } from "./Evidence.tsx";
import { LedgerTasks } from "./LedgerTasks.tsx";
import { LongText } from "./LongText.tsx";
import type { ReadEvidence } from "./ledgerEvidence.ts";
import { towerDigest } from "./ledgerGroups.ts";
import { buildLedgerModel, ledgerItems, recordLine } from "./ledgerView.ts";
import type { NoteActions, PinControl } from "./NoteButtons.tsx";

const KIND_LABELS: Record<string, string> = {
  message: t("Chat message"),
  file_slice: t("Part of a file"),
  note: t("Note"),
};

/** Ledger: overview, pins and notes grouped by task; tower internals live in a collapsed technical section. */
export function LedgerPanel(props: {
  session: SessionView | null;
  tower: TowerSnapshot | null;
  towerBusy: boolean;
  pinUnsupported: boolean;
  readEvidence?: ReadEvidence;
  noteActions?: NoteActions;
  onRefreshTower: () => void;
  onTogglePin: (kind: "message" | "file_slice" | "note", id: string, pinned: boolean) => void;
}) {
  const [showRaw, setShowRaw] = createSignal(false);
  const current = () =>
    props.tower && props.session && props.tower.sessionId === props.session.session_id ? props.tower : null;
  const digest = createMemo(() => towerDigest(current()?.raw));
  // The session object is new with every event; its notes are not.
  const notes = createMemo(() => props.session?.ledgerNotes);
  const model = createMemo(() => buildLedgerModel(ledgerItems(notes() ?? [])));
  const prefix = () => "ledger:" + (props.session?.session_id ?? "");
  const pin: PinControl = {
    get disabled() {
      return props.pinUnsupported;
    },
    toggle: (id, pinned) => props.onTogglePin("note", id, pinned),
  };
  const blocked = () => model().open.filter((card) => card.status === "blocked").length;
  const messageLabel = (id: string) => {
    const message = props.session?.messages.find((m) => m.message_id === id);
    return (
      message?.text &&
      (message.role === "user" ? t("You:") : t("Assistant:")) + message.text.replace(/\s+/g, " ").trim()
    );
  };
  const noteLabel = (id: string) => {
    const { open, closed, loose } = model();
    for (const card of [...open, ...closed]) {
      const record = [card.latest, ...card.history].find((r) => r.noteId === id);
      if (record) return t("{title}: {text}", { title: card.title, text: recordLine(record) });
    }
    const record = loose.find((r) => r.noteId === id);
    return record && recordLine(record);
  };
  /** What was pinned rather than its internal id. */
  const pinnedText = (item: PinnedItem) =>
    item.label ||
    (item.target_kind === "message" && messageLabel(item.target_id)) ||
    (item.target_kind === "note" && noteLabel(item.target_id)) ||
    item.target_id;
  return (
    <div class="ledger">
      <Show
        when={props.session?.claudeInTurnHandoff?.enabled === false ? props.session.claudeInTurnHandoff : undefined}
      >
        {(mode) => (
          <p class="inline-note">{serverText(mode().message ?? t("New windows inside a Claude turn are off"))}</p>
        )}
      </Show>

      <section class="lg-overview">
        <div class="sec-head">
          <h4>{t("Overview")}</h4>
          <button
            type="button"
            class="btn-ghost btn-sm"
            disabled={!props.session || props.towerBusy}
            title={!props.session ? t("Choose a session first") : t("Read a snapshot of this session")}
            onClick={props.onRefreshTower}
          >
            <Icon name="refresh" size={14} />
            {props.towerBusy ? t("Reading…") : t("Refresh")}
          </button>
        </div>
        <Show when={props.session} fallback={<p class="empty-hint">{t("No session chosen")}</p>}>
          <p class="lg-stats">
            <span class="st-active">{t("{n} in progress", { n: model().open.length - blocked() })}</span>
            <Show when={blocked()}>
              <span class="st-blocked">{t("{n} blocked", { n: blocked() })}</span>
            </Show>
            <span>{t("{n} finished", { n: model().closed.length })}</span>
            <span>{count(props.session?.ledgerNotes.length ?? 0, "{n} entry in all", "{n} entries in all")}</span>
          </p>
          <Show
            when={digest().summary}
            fallback={
              <Show when={!current()}>
                <p class="empty-hint">
                  {props.towerBusy
                    ? t("Reading the overview…")
                    : t("The overview has not been read yet. Click Refresh.")}
                </p>
              </Show>
            }
          >
            <LongText text={digest().summary} foldId={prefix() + ":summary"} limit={200} />
          </Show>
        </Show>
      </section>

      <Show when={props.session?.pinnedItems.length}>
        <section class="lg-sec">
          <div class="sec-head">
            <h4>{t("Pinned")}</h4>
            <span class="count">{props.session?.pinnedItems.length}</span>
          </div>
          <ul class="lg-pins">
            <For each={props.session?.pinnedItems ?? []}>
              {(item) => (
                <li class="ledger-item">
                  <span class="tag">{KIND_LABELS[item.target_kind] ?? item.target_kind}</span>
                  <span
                    class="lg-pin-text"
                    classList={{ mono: item.target_kind === "file_slice" }}
                    title={item.target_id}
                  >
                    {pinnedText(item)}
                  </span>
                  <Show when={!props.pinUnsupported}>
                    <button
                      type="button"
                      class="btn-ghost btn-sm"
                      onClick={() => props.onTogglePin(item.target_kind, item.target_id, false)}
                    >
                      {t("Unpin")}
                    </button>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>

      <EvidenceReader.Provider
        value={() =>
          props.session && props.readEvidence
            ? { sessionId: props.session.session_id, read: props.readEvidence }
            : undefined
        }
      >
        <LedgerTasks
          model={model()}
          foldPrefix={prefix()}
          pin={pin}
          noteActions={props.noteActions}
          emptyText={t("No notes yet")}
        />
      </EvidenceReader.Provider>

      <Show when={!props.pinUnsupported && props.session && !props.session.pinnedItems.length}>
        <p class="empty-hint lg-pin-hint">{t("Nothing is pinned yet. The menu of a message has Pin.")}</p>
      </Show>

      <Fold
        class="lg-tech"
        id={prefix() + ":tech"}
        summary={
          <>
            <span class="chev" aria-hidden="true" />
            {t("Memory tower · technical details")}
          </>
        }
      >
        <div class="lg-tech-body">
          <Show when={props.session?.claudeInTurnHandoff?.enabled}>
            <p class="empty-hint">{t("The last turn of the Claude SDK could start a new window inside the turn")}</p>
          </Show>
          <Show
            when={current()}
            fallback={
              <p class="empty-hint">
                {props.session ? t("The snapshot of the memory tower has not been read yet.") : t("No session chosen")}
              </p>
            }
          >
            {(snap) => (
              <>
                <For each={digest().rows}>
                  {(row) => (
                    <div class="kv">
                      <span>{row.label}</span>
                      <b>{row.value}</b>
                    </div>
                  )}
                </For>
                <div class="kv">
                  <span>{t("Version of the snapshot")}</span>
                  <b class="mono">#{snap().revision}</b>
                </div>
                <button type="button" class="btn-link" aria-expanded={showRaw()} onClick={() => setShowRaw((v) => !v)}>
                  {showRaw() ? t("Hide the raw text") : t("Show the raw text")}{" "}
                  <Icon name={showRaw() ? "down" : "chevron"} size={13} />
                </button>
                <Show when={showRaw()}>
                  <section aria-label={t("Snapshot of the memory tower #{revision}", { revision: snap().revision })}>
                    <pre class="raw-snapshot">{snap().text}</pre>
                  </section>
                </Show>
              </>
            )}
          </Show>
        </div>
      </Fold>
    </div>
  );
}
