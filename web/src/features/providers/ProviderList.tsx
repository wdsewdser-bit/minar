import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { zhOnly } from "../../lib/text.ts";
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
        title: "放弃未保存的改动？",
        text: "这份供应商配置有未保存的改动，收起会丢弃草稿。",
        confirm: "放弃并收起",
      });
    if (editDirty() && !(await lose())) return;
    setEditing(editing() === id ? "" : id);
  };
  return (
    <>
      <div class="note-box">
        原生 API 直连上游，不经过 CPA。直接填写的密钥保存在服务端本机的系统凭据库中，保存后不会回显。
      </div>
      <Show when={props.checkError}>
        <p class="inline-alert" role="alert">
          检测失败：{zhOnly(props.checkError)}
        </p>
      </Show>
      <div class="provider-list">
        {/* A refresh brings new objects. Rows made from them would rebuild the cards and drop an open form. */}
        <For each={props.items.map((p) => p.provider_id)} fallback={<p class="empty-hint">尚未取得供应商列表</p>}>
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
              添加原生 API 供应商
            </button>
          }
        >
          <div class="card provider-card editing">
            <div class="provider-head">
              <strong>添加原生 API 供应商</strong>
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
