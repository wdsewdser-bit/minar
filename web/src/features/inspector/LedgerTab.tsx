import { type JSX, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";

/** The form for a new note. */
export interface NoteDraft {
  open: boolean;
  kind: string;
  text: string;
  pinned: boolean;
}

/** The ledger of the session, given as children, with a form to add a note by hand. */
export function LedgerTab(props: {
  draft: NoteDraft;
  onDraft: (change: Partial<NoteDraft>) => void;
  /** Missing when the server cannot change notes. */
  onSave?: () => void;
  saving: boolean;
  children: JSX.Element;
}) {
  return (
    <>
      <div class="sec-head">
        <span>{t("Ledger and pins (kept in every window)")}</span>
        <Show when={props.onSave}>
          <button type="button" class="usage-link" onClick={() => props.onDraft({ open: !props.draft.open })}>
            {props.draft.open ? t("Hide") : t("+ Add a rule")}
          </button>
        </Show>
      </div>

      <Show when={props.draft.open && props.onSave}>
        <form
          class="panel-card insp-form"
          onSubmit={(event) => {
            event.preventDefault();
            props.onSave?.();
          }}
        >
          <div class="insp-form-row">
            <select
              aria-label={t("Kind of entry")}
              value={props.draft.kind}
              onChange={(e) => props.onDraft({ kind: e.currentTarget.value })}
            >
              <option value="constraint">{t("Rule (constraint)")}</option>
              <option value="progress">{t("Progress")}</option>
              <option value="decision">{t("Decision")}</option>
              <option value="reasoning">{t("Reason (reasoning)")}</option>
            </select>
            <label class="inline-check">
              <input
                type="checkbox"
                checked={props.draft.pinned}
                onChange={(e) => props.onDraft({ pinned: e.currentTarget.checked })}
              />
              <span>{t("Pin")}</span>
            </label>
          </div>
          <textarea
            rows={2}
            placeholder={t("A rule, a goal or a result that every new window must know…")}
            value={props.draft.text}
            onInput={(e) => props.onDraft({ text: e.currentTarget.value })}
          />
          <div class="insp-form-actions">
            <button type="button" class="btn-secondary btn-sm" onClick={() => props.onDraft({ open: false })}>
              {t("Cancel")}
            </button>
            <button type="submit" class="btn-primary btn-sm" disabled={!props.draft.text.trim() || props.saving}>
              {t("Save entry")}
            </button>
          </div>
        </form>
      </Show>

      <div class="insp-ledger-host">{props.children}</div>
    </>
  );
}
