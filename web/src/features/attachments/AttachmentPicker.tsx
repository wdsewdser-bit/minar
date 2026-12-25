import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { formatBytes } from "../../lib/format/bytes.ts";
import { DRAINING_NOTICE } from "../../rpc/hotRetry.ts";
import type { AttachmentDraft } from "./attachments.ts";

/** The attachment button (bottom left of the composer) and the drafts (above the field) are rendered apart. */
export function AttachmentPicker(props: {
  items: AttachmentDraft[];
  onFiles: (f: File[]) => void;
  onRemove: (k: string) => void;
  onRetry: (a: AttachmentDraft) => void;
  notice?: string;
  part?: "button" | "drafts";
}) {
  let input: HTMLInputElement | undefined;
  const button = () => (
    <>
      <button
        class="attachment-add icon-btn"
        type="button"
        aria-label={t("Add a picture or a file")}
        title={t("Add a picture or a file (pasting and dropping work as well)")}
        onClick={() => input?.click()}
      >
        <Icon name="plus" size={16} />
      </button>
      <input
        ref={input}
        hidden
        type="file"
        multiple
        aria-label={t("Choose pictures or files")}
        onChange={(e) => {
          props.onFiles(Array.from(e.currentTarget.files ?? []));
          e.currentTarget.value = "";
        }}
      />
    </>
  );
  const drafts = () => (
    <>
      <Show when={props.items.length}>
        <div class="attachment-drafts">
          <For each={props.items}>
            {(a) => (
              <div class={`attachment-card is-${a.status}`}>
                <Show
                  when={a.preview}
                  fallback={
                    <span class="attachment-icon">
                      <Icon name="file" size={18} />
                    </span>
                  }
                >
                  <img src={a.preview} alt={a.file.name} />
                </Show>
                <span class="attachment-meta">
                  <span class="attachment-name" title={a.file.name}>
                    {a.file.name}
                  </span>
                  <span class="attachment-state">
                    <Show when={a.status === "uploading" && a.waiting}>
                      <Icon name="clock" size={12} />
                      <span role="status">{DRAINING_NOTICE}</span>
                    </Show>
                    <Show when={a.status === "uploading" && !a.waiting}>
                      <progress max="100" value={a.progress} />
                      <span>{t("Uploading {percent}%", { percent: a.progress })}</span>
                    </Show>
                    <Show when={a.status === "staged"}>
                      <Icon name="clock" size={12} />
                      <span>{t("Uploaded when you send · {size}", { size: formatBytes(a.file.size) })}</span>
                    </Show>
                    <Show when={a.status === "ready"}>
                      <Icon name="check" size={12} />
                      <span>{t("Uploaded · {size}", { size: formatBytes(a.file.size) })}</span>
                    </Show>
                    <Show when={a.status === "failed"}>
                      <span role="alert" class="warn-text">
                        {a.error?.startsWith(t("Not uploaded"))
                          ? a.error
                          : t("Not uploaded: {error}", { error: a.error ?? "" })}
                      </span>
                      <button type="button" class="btn-link" onClick={() => props.onRetry(a)}>
                        {t("Try again")}
                      </button>
                    </Show>
                  </span>
                </span>
                <button
                  type="button"
                  class="icon-btn attachment-remove"
                  aria-label={t("Remove {name}", { name: a.file.name })}
                  onClick={() => props.onRemove(a.key)}
                >
                  <Icon name="close" size={13} />
                </button>
              </div>
            )}
          </For>
        </div>
      </Show>
      <Show when={props.notice && props.items.some((a) => a.file.type.startsWith("image/"))}>
        <div class="attachment-notice" role="status">
          {props.notice}
        </div>
      </Show>
    </>
  );
  return (
    <>
      {props.part !== "drafts" && button()}
      {props.part !== "button" && drafts()}
    </>
  );
}
