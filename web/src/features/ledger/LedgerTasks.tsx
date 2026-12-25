import { createMemo, For, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { count, t } from "../../i18n/translate.ts";
import { Evidence } from "./Evidence.tsx";
import { LedgerTaskCard } from "./LedgerTaskCard.tsx";
import { LongText } from "./LongText.tsx";
import type { LedgerModel, LedgerRecord } from "./ledgerView.ts";
import { NoteActionButtons, type NoteActions, PinButton, type PinControl } from "./NoteButtons.tsx";
import { Flags, StatusChip } from "./NoteMarks.tsx";

const NOTE_KINDS: Record<string, string> = {
  note: t("Note"),
  progress: t("Progress"),
  decision: t("Decision"),
  constraint: t("Rule"),
  reasoning: t("Explanation"),
};

function formatLooseText(record: LedgerRecord): string {
  const raw = record.text || record.content;
  if (!raw?.trim().startsWith("{")) return raw;
  try {
    const obj = JSON.parse(raw);
    if (obj && typeof obj === "object" && !Array.isArray(obj)) {
      const lines: string[] = [];
      for (const [k, v] of Object.entries(obj)) {
        if (v === undefined || v === null || v === "" || (Array.isArray(v) && v.length === 0)) continue;
        lines.push(k + ": " + (typeof v === "string" ? v : JSON.stringify(v)));
      }
      if (lines.length > 0) return lines.join("\n");
    }
  } catch {}
  return raw;
}

/** Task cards plus loose notes; shared with the subagent ledger tab. */
export function LedgerTasks(props: {
  model: LedgerModel;
  foldPrefix: string;
  pin?: PinControl;
  noteActions?: NoteActions;
  emptyText: string;
}) {
  const openIds = createMemo(() => props.model.open.map((card) => card.id));
  const closedIds = createMemo(() => props.model.closed.map((card) => card.id));
  const byId = createMemo(() => new Map([...props.model.open, ...props.model.closed].map((card) => [card.id, card])));
  const closedKey = () => props.foldPrefix + ":closed";
  // Keyed by task id so new records keep cards and fold state.
  const Card = (cardProps: { id: string }) => (
    <Show when={byId().get(cardProps.id)}>
      {(card) => (
        <LedgerTaskCard
          card={card()}
          foldKey={props.foldPrefix + ":task:" + cardProps.id}
          pin={props.pin}
          noteActions={props.noteActions}
        />
      )}
    </Show>
  );
  return (
    <Show
      when={openIds().length || closedIds().length || props.model.loose.length}
      fallback={<p class="empty-hint">{props.emptyText}</p>}
    >
      <Show when={openIds().length || closedIds().length}>
        <section class="lg-sec">
          <div class="sec-head">
            <h4>{t("Tasks")}</h4>
            <span class="count">{t("{n} open", { n: openIds().length })}</span>
          </div>
          <For each={openIds()} fallback={<p class="empty-hint">{t("No task is in progress")}</p>}>
            {(id) => <Card id={id} />}
          </For>
          <Show when={closedIds().length}>
            <Fold
              class="lg-closed"
              id={closedKey()}
              summary={
                <>
                  <span class="chev" aria-hidden="true" />
                  {count(closedIds().length, "{n} finished task", "{n} finished tasks")}
                </>
              }
            >
              <For each={closedIds()}>{(id) => <Card id={id} />}</For>
            </Fold>
          </Show>
        </section>
      </Show>
      <Show when={props.model.loose.length}>
        <section class="lg-sec">
          <div class="sec-head">
            <h4>{t("Other notes")}</h4>
            <span class="count">{props.model.loose.length}</span>
          </div>
          <ul class="lg-loose">
            <For each={props.model.loose}>
              {(record) => (
                <li class="lg-note">
                  <div class="lg-meta">
                    <Show when={record.kind}>
                      <span class="tag">{NOTE_KINDS[record.kind!] ?? record.kind}</span>
                    </Show>
                    <StatusChip status={record.status} />
                    <Flags record={record} />
                    <Evidence record={record} />
                    <span class="spacer" />
                    <PinButton record={record} pin={props.pin} />
                    <NoteActionButtons record={record} actions={props.noteActions} />
                  </div>
                  <LongText
                    text={formatLooseText(record)}
                    foldId={props.foldPrefix + ":note:" + (record.noteId ?? record.seq)}
                  />
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>
    </Show>
  );
}
