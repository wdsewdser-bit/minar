import { batch, createSignal, For, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import type { ProviderDeleteResult } from "../../types.ts";
import { providerDeleteError } from "./providerStatus.ts";

type Reference = ProviderDeleteResult["references"][number];

const referenceText = (r: Reference) =>
  r.kind === "tier"
    ? `档位 ${r.tier ?? "?"}（${r.scope === "project" ? "项目" : "本机"}）${r.primary ? "主模型" : ""}${r.fallback ? "备选" : ""}`
    : `会话「${r.title || r.session_id}」`;

function References(props: { items: Reference[] }) {
  return (
    <ul class="ref-list">
      <For each={props.items}>{(r) => <li>{referenceText(r)}</li>}</For>
    </ul>
  );
}

/**
 * Asks before a provider is deleted. When tiers or sessions still use it, the server deletes nothing and
 * names them; a second yes deletes it anyway.
 */
export function ProviderDeletion(props: {
  id: string;
  onDelete: (id: string, force: boolean) => Promise<ProviderDeleteResult>;
  onClose: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const [deleted, setDeleted] = createSignal(false);
  /** Missing until the server has looked for them. */
  const [references, setReferences] = createSignal<Reference[]>();
  const confirm = async () => {
    setBusy(true);
    setError("");
    try {
      const result = await props.onDelete(props.id, references() !== undefined);
      batch(() => {
        setDeleted(result.deleted);
        setReferences(result.references ?? []);
      });
    } catch (e) {
      setError(providerDeleteError(e));
    }
    setBusy(false);
  };
  return (
    <Dialog
      title={deleted() ? "供应商已删除" : `删除供应商「${props.id}」？`}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <Show
          when={!deleted()}
          fallback={
            <button type="button" class="btn-primary" onClick={props.onClose}>
              知道了
            </button>
          }
        >
          <button type="button" class="btn-secondary" disabled={busy()} onClick={props.onClose}>
            取消
          </button>
          <button type="button" class="btn-danger" disabled={busy()} onClick={() => void confirm()}>
            {busy() ? "处理中…" : references() ? "仍然删除" : "确认删除"}
          </button>
        </Show>
      }
    >
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
      <Show
        when={deleted()}
        fallback={
          <>
            <p>删除后会移除该供应商配置并清理它在本机保存的密钥变量（不会撤销远端账号）。</p>
            <Show when={!references()}>
              <p class="muted">删除前会先检查是否有档位或会话在用它。</p>
            </Show>
            <Show when={references()?.length}>
              <p>以下档位和会话仍引用它。删除后它们会显示“已失效”，发送前需要重新选择模型，不会自动换成别的供应商：</p>
              <References items={references()!} />
            </Show>
          </>
        }
      >
        <p>已删除「{props.id}」。</p>
        <Show when={references()?.length}>
          <p class="inline-alert">以下档位或会话仍指向它，已标为“已失效”，请到“模型档位”或会话里重新选择：</p>
          <References items={references()!} />
        </Show>
      </Show>
    </Dialog>
  );
}
