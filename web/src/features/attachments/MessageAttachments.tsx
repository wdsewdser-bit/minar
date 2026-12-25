import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { formatBytes } from "../../lib/format/bytes.ts";
import type { UploadedAttachment } from "../../types.ts";
import { attachmentUrl } from "./attachments.ts";

/** Attachments of a message as file cards with name and size; the hints meant for the model are not shown. */
export function MessageAttachments(props: { items?: UploadedAttachment[]; delivery?: string }) {
  return (
    <Show when={props.items?.length}>
      <div class="message-attachments">
        <For each={props.items}>
          {(a) => (
            <a
              class={a.blob.media_type.startsWith("image/") ? "att image" : "att file"}
              href={attachmentUrl(a)}
              target="_blank"
              rel="noopener noreferrer"
              download={!a.blob.media_type.startsWith("image/") ? a.name : undefined}
              title={a.name}
            >
              <Show
                when={a.blob.media_type.startsWith("image/")}
                fallback={
                  <span class="attachment-icon">
                    <Icon name="file" size={18} />
                  </span>
                }
              >
                <img src={attachmentUrl(a)} alt={a.name} loading="lazy" />
              </Show>
              <span class="attachment-meta">
                <span class="attachment-name">{a.name}</span>
                <span class="attachment-state">
                  {typeof a.blob.bytes === "number" ? formatBytes(a.blob.bytes) : ""}
                </span>
              </span>
              <Show when={a.blob.media_type.startsWith("image/") && props.delivery === "skipped"}>
                <span class="attachment-notice">{t("Picture not delivered")}</span>
              </Show>
            </a>
          )}
        </For>
      </div>
    </Show>
  );
}
