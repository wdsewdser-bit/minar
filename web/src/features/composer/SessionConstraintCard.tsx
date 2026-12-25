import { createSignal, onCleanup, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { t } from "../../i18n/translate.ts";
import { explainError } from "../../lib/errors.ts";
import { formatTime } from "../../lib/format/time.ts";
import {
  CONSTRAINT_MAX_BYTES,
  type ConstraintView,
  constraintBytes,
  readConstraintView,
  validConstraint,
} from "./sessionConstraint.ts";

export function SessionConstraintCard(props: {
  canManage: boolean;
  canEdit: boolean;
  load: () => Promise<unknown>;
  save: (revision: string, text: string | null) => Promise<void>;
}) {
  const [open, setOpen] = createSignal(false);
  const [loading, setLoading] = createSignal(false);
  const [saving, setSaving] = createSignal(false);
  const [view, setView] = createSignal<ConstraintView>();
  const [draft, setDraft] = createSignal("");
  const [revoke, setRevoke] = createSignal(false);
  const [error, setError] = createSignal("");
  const [feedback, setFeedback] = createSignal("");
  let generation = 0;
  onCleanup(() => {
    generation++;
  });

  const load = async (ticket = ++generation) => {
    setLoading(true);
    setView(undefined);
    setError("");
    try {
      const view = readConstraintView(await props.load());
      if (ticket !== generation) return;
      if (!view) {
        setError(t("The server gave no usable answer about the task rules."));
        return;
      }
      setView(view);
      setDraft(view.constraint?.text ?? "");
      setRevoke(false);
    } catch (e) {
      if (ticket === generation) setError(explainError(e));
    } finally {
      if (ticket === generation) setLoading(false);
    }
  };

  const close = () => {
    if (saving()) return;
    generation++;
    setOpen(false);
  };
  const editReady = () => props.canManage && props.canEdit && !!view() && !loading() && !saving();
  const save = async (text: string | null) => {
    const before = view();
    if (
      !before ||
      !editReady() ||
      (text !== null && (!validConstraint(text) || text === before.constraint?.text)) ||
      (text === null && (!before.constraint || !revoke()))
    )
      return;
    const ticket = generation;
    setSaving(true);
    setError("");
    setFeedback("");
    try {
      // Use the revision the person actually reviewed, not a later optimistic revision.
      await props.save(before.revision, text);
      if (ticket !== generation) return;
      setFeedback(text === null ? t("Switched off.") : t("Saved."));
      await load(ticket);
    } catch (e) {
      if (ticket === generation) setError(explainError(e));
    } finally {
      if (ticket === generation) setSaving(false);
    }
  };

  return (
    <>
      <button
        type="button"
        class="status-link"
        onClick={() => {
          setOpen(true);
          setFeedback("");
          void load();
        }}
        title={t("Rules that the main model of this session always has")}
      >
        {t("Task rules")}
      </button>
      <Show when={open()}>
        <Dialog
          title={t("Task rules of the session")}
          onClose={close}
          busy={saving()}
          footer={
            <>
              <button type="button" class="btn-secondary" onClick={close} disabled={saving()}>
                {t("Close")}
              </button>
              <Show when={view()?.constraint && props.canManage}>
                <button
                  type="button"
                  class="btn-secondary"
                  disabled={!editReady()}
                  onClick={() => {
                    if (revoke()) void save(null);
                    else setRevoke(true);
                  }}
                >
                  {revoke() ? t("Yes, switch off") : t("Switch off")}
                </button>
              </Show>
              <Show when={view() && props.canManage && !revoke()}>
                <button
                  type="button"
                  class="btn-primary"
                  disabled={!editReady() || !validConstraint(draft()) || draft() === view()?.constraint?.text}
                  onClick={() => void save(draft())}
                >
                  {view()?.constraint ? t("Replace") : t("Switch on")}
                </button>
              </Show>
            </>
          }
        >
          <p class="muted">
            {t(
              "From the next message on, the main model of this session has them, on every channel. Subagents and the requests that keep the cache warm do not get them. They are not permissions for tools.",
            )}
          </p>
          <Show when={loading()}>
            <p class="muted" role="status">
              {t("Reading the task rules…")}
            </p>
          </Show>
          <Show when={view()} keyed>
            {(current) => (
              <>
                <Show when={current.constraint} keyed fallback={<p class="muted">{t("No task rules yet.")}</p>}>
                  {(card) => (
                    <p class="muted" title={card.source.device_id}>
                      {t("Set by {device} · revision {revision} · ", {
                        device: card.source.device_label || t("a managing device"),
                        revision: card.source.seq,
                      })}
                      {formatTime(card.source.at_ms)}
                    </p>
                  )}
                </Show>
                <Show when={!props.canManage}>
                  <p class="muted">
                    {t(
                      "This device can only read them. To set, replace or switch them off, it needs the rights to manage and to send.",
                    )}
                  </p>
                </Show>
                <Show when={props.canManage && !props.canEdit}>
                  <p class="muted">
                    {t("They can be changed only while the session is connected, idle and not archived.")}
                  </p>
                </Show>
                <Show when={props.canManage || current.constraint}>
                  <label class="field">
                    <span>{t("Text of the rules")}</span>
                    <textarea
                      class="code-input session-constraint-text"
                      rows={4}
                      value={props.canManage ? draft() : (current.constraint?.text ?? "")}
                      readonly={!editReady()}
                      onInput={(e) => {
                        setDraft(e.currentTarget.value);
                        setRevoke(false);
                      }}
                    />
                  </label>
                </Show>
                <Show when={props.canManage}>
                  <p class="muted">
                    {t("{bytes} / {limit} bytes", { bytes: constraintBytes(draft()), limit: CONSTRAINT_MAX_BYTES })}
                  </p>
                </Show>
                <Show when={revoke()}>
                  <p>{t("Switching off only stops sending them from now on. Nothing of the session is deleted.")}</p>
                </Show>
              </>
            )}
          </Show>
          <Show when={feedback()}>
            <p role="status">{feedback()}</p>
          </Show>
          <Show when={error()}>
            <p role="alert" class="warn-text">
              {error()}
            </p>
            <button type="button" class="btn-secondary" disabled={saving() || loading()} onClick={() => void load()}>
              {t("Read again (drops the draft)")}
            </button>
          </Show>
        </Dialog>
      </Show>
    </>
  );
}
