import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { formatBytes } from "../../lib/format/bytes.ts";
import type { UploadedAttachment } from "../../types.ts";
import { attachmentUrl } from "./attachments.ts";

/** 消息里的附件只显示文件卡（名称、大小）；给模型的内部提示不显示 / Message attachments show file cards only. */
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
                <span class="attachment-notice">图片未送达</span>
              </Show>
            </a>
          )}
        </For>
      </div>
    </Show>
  );
}
