import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import type { ProviderSave, ProviderStatus } from "../../rpc/wire.ts";
import type { ProviderDeleteResult } from "../../types.ts";
import { ProviderCard } from "./ProviderCard.tsx";
import { ProviderDeletion } from "./ProviderDeletion.tsx";
import { ProviderForm } from "./ProviderForm.tsx";
import {
  discoveredModels,
  EMPTY_PROVIDER_DRAFT,
  isNativeApi,
  type ProviderDraft,
  providerPayload,
  savedProviderDraft,
} from "./providerDraft.ts";

const isBuiltin = (p: ProviderStatus) => p.provider_id === "chatgpt" || p.kind === "chatgpt";

/** The providers as cards: check one again, edit it in its card, add one, delete one. */
export function ProviderList(props: {
  items: ProviderStatus[];
  onRecheck: (id: string) => void;
  /** The provider that is being checked. */
  busyId: string;
  checkError: string;
  canManage: boolean;
  onSave: (provider: ProviderSave) => Promise<string>;
  onDelete?: (id: string, force: boolean) => Promise<ProviderDeleteResult>;
  /** Called with the way to close the forms while one of them has changes that are not saved. */
  onUnsavedForm?: (form?: { close: () => void }) => void;
}) {
  const [editing, setEditing] = createSignal("");
  const [adding, setAdding] = createSignal(false);
  const [deleting, setDeleting] = createSignal("");
  const [editDirty, setEditDirty] = createSignal(false);
  const [addDirty, setAddDirty] = createSignal(false);
  const close = () => {
    setEditing("");
    setAdding(false);
  };
  createEffect(() => props.onUnsavedForm?.(editDirty() || addDirty() ? { close } : undefined));
  onCleanup(() => props.onUnsavedForm?.());
  const save = (d: ProviderDraft) =>
    props.onSave(providerPayload(d, discoveredModels(props.items.find((p) => p.provider_id === d.id))));
  const saveNew = async (d: ProviderDraft) => {
    const note = await save(d);
    setAdding(false);
    return note;
  };
  const toggleForm = async (id: string) => {
    const lose = () =>
      confirmDialog({
        title: t("Discard the unsaved changes?"),
        text: t("The settings of this provider have unsaved changes. Hiding them discards the draft."),
        confirm: t("Discard and hide"),
      });
    if (editDirty() && !(await lose())) return;
    setEditing(editing() === id ? "" : id);
  };
  return (
    <>
      <div class="note-box">
        {t(
          "A native API is called directly, without CPA. A key you type in is saved only on the computer that runs the server and is never shown again.",
        )}
      </div>
      <Show when={props.checkError}>
        <p class="inline-alert" role="alert">
          {t("The check failed: {error}", { error: serverText(props.checkError) })}
        </p>
      </Show>
      <div class="provider-list">
        {/* A refresh brings new objects. Rows made from them would rebuild the cards and drop an open form. */}
        <For
          each={props.items.map((p) => p.provider_id)}
          fallback={<p class="empty-hint">{t("The list of providers is not here yet")}</p>}
        >
          {(id) => (
            <Show when={props.items.find((p) => p.provider_id === id)}>
              {(p) => (
                <ProviderCard
                  provider={p()}
                  checking={props.busyId === id}
                  checkBusy={!!props.busyId}
                  editing={editing() === id}
                  onRecheck={() => props.onRecheck(id)}
                  onEdit={props.canManage && isNativeApi(p().kind) ? () => void toggleForm(id) : undefined}
                  onDelete={props.canManage && props.onDelete && !isBuiltin(p()) ? () => setDeleting(id) : undefined}
                >
                  <ProviderForm
                    initial={savedProviderDraft(p())}
                    idLocked
                    onDirtyChange={setEditDirty}
                    onSave={save}
                    onCancel={() => setEditing("")}
                  />
                </ProviderCard>
              )}
            </Show>
          )}
        </For>
      </div>

      <Show when={props.canManage}>
        <Show
          when={adding()}
          fallback={
            <button type="button" class="btn-secondary add-provider" onClick={() => setAdding(true)}>
              <Icon name="plus" size={14} />
              {t("Add a provider with a native API")}
            </button>
          }
        >
          <div class="card provider-card editing">
            <div class="provider-head">
              <strong>{t("Add a provider with a native API")}</strong>
            </div>
            <ProviderForm
              initial={EMPTY_PROVIDER_DRAFT}
              onDirtyChange={setAddDirty}
              onSave={saveNew}
              onCancel={() => setAdding(false)}
            />
          </div>
        </Show>
      </Show>

      <Show when={deleting()} keyed>
        {(id) => <ProviderDeletion id={id} onDelete={props.onDelete!} onClose={() => setDeleting("")} />}
      </Show>
    </>
  );
}
