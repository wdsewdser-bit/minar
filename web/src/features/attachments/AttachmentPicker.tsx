import { createSignal, For, onCleanup, Show } from "solid-js";
import { Icon } from "../../components/ui.tsx";
import { formatBytes } from "../../lib/format/bytes.ts";
import { randomUuid } from "../../lib/uuid.ts";
import { DRAINING_NOTICE } from "../../rpc/hotRetry.ts";
import type { UploadedAttachment } from "../../types.ts";
import { type AttachmentDraft, attachmentUrl, fileError, uploadFile } from "./attachments.ts";
import "./attachments.css";
export function createAttachmentDrafts(
  session: () => string | undefined,
  csrf: () => string,
  notice: (s: string) => void,
) {
  const [all, setAll] = createSignal<AttachmentDraft[]>([]);
  const aborters = new Map<string, () => void>();
  // 没有会话时附件先暂存在本机（session 为空串），首条消息建好会话后再上传 / Without a session, files are staged locally and uploaded once the first send creates one.
  const items = () => all().filter((a) => a.session === (session() ?? ""));
  const patch = (key: string, value: Partial<AttachmentDraft>) =>
    setAll((a) => a.map((x) => (x.key === key ? { ...x, ...value } : x)));
  const upload = (a: AttachmentDraft): Promise<UploadedAttachment> => {
    patch(a.key, { status: "uploading", error: undefined, progress: 0 });
    const task = uploadFile(
      a.session,
      a.file,
      csrf(),
      (n) => patch(a.key, { progress: n }),
      (waiting) => patch(a.key, { waiting }),
    );
    aborters.set(a.key, task.abort);
    return task.promise
      .then(
        (uploaded) => {
          patch(a.key, { uploaded, status: "ready", progress: 100 });
          return uploaded;
        },
        (e) => {
          patch(a.key, { status: "failed", error: String(e.message ?? e) });
          throw e;
        },
      )
      .finally(() => aborters.delete(a.key));
  };
  const add = (files: File[]) => {
    const sid = session() ?? "";
    for (const file of files) {
      const error = fileError(file);
      if (error) {
        notice(error);
        continue;
      }
      if (items().length >= 20) {
        notice("每条消息最多 20 个附件");
        break;
      }
      const a: AttachmentDraft = {
        key: randomUuid(),
        session: sid,
        file,
        status: sid ? "uploading" : "staged",
        progress: 0,
        preview: file.type.startsWith("image/") ? URL.createObjectURL(file) : undefined,
      };
      setAll((v) => [...v, a]);
      if (sid) void upload(a).catch(() => {});
    }
  };
  /** 把暂存的附件交给新建好的会话并上传，全部成功才返回 id / Hand staged files to the new session; resolves with ids once all uploaded. */
  const adopt = async (sid: string): Promise<string[]> => {
    const staged = all().filter((a) => a.session === "" && a.status === "staged");
    if (!staged.length) return [];
    setAll((v) => v.map((a) => (a.session === "" && a.status === "staged" ? { ...a, session: sid } : a)));
    const uploaded = await Promise.all(staged.map((a) => upload({ ...a, session: sid })));
    return uploaded.map((u) => u.id);
  };
  const remove = (key: string) => {
    const a = all().find((a) => a.key === key);
    aborters.get(key)?.();
    aborters.delete(key);
    if (a?.preview) URL.revokeObjectURL(a.preview);
    setAll((v) => v.filter((a) => a.key !== key));
  };
  const clear = () => {
    for (const a of items()) remove(a.key);
  };
  onCleanup(() => {
    for (const f of aborters.values()) f();
    for (const a of all()) if (a.preview) URL.revokeObjectURL(a.preview);
  });
  return {
    items,
    clearAll: () => {
      for (const a of all()) remove(a.key);
    },
    hasDraft: () => all().length > 0,
    add,
    adopt,
    remove,
    retry: (a: AttachmentDraft) => {
      void upload(a).catch(() => {});
    },
    clear,
    staged: () => items().some((a) => a.status === "staged"),
    ready: () => items().every((a) => a.status === "ready" || a.status === "staged"),
    ids: () => items().flatMap((a) => (a.uploaded ? [a.uploaded.id] : [])),
  };
}
/** 附件入口：按钮（放在输入栏左下）与草稿卡（放在输入框上方）分开渲染 / Button and draft cards render separately. */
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
        aria-label="添加图片或文件"
        title="添加图片或文件（也可粘贴或拖入）"
        onClick={() => input?.click()}
      >
        <Icon name="plus" size={16} />
      </button>
      <input
        ref={input}
        hidden
        type="file"
        multiple
        aria-label="选择图片或文件"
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
                      <span>上传中 {a.progress}%</span>
                    </Show>
                    <Show when={a.status === "staged"}>
                      <Icon name="clock" size={12} />
                      <span>发送时上传 · {formatBytes(a.file.size)}</span>
                    </Show>
                    <Show when={a.status === "ready"}>
                      <Icon name="check" size={12} />
                      <span>已上传 · {formatBytes(a.file.size)}</span>
                    </Show>
                    <Show when={a.status === "failed"}>
                      <span role="alert" class="warn-text">
                        {a.error?.startsWith("上传失败") ? a.error : `上传失败：${a.error}`}
                      </span>
                      <button type="button" class="btn-link" onClick={() => props.onRetry(a)}>
                        重试
                      </button>
                    </Show>
                  </span>
                </span>
                <button
                  type="button"
                  class="icon-btn attachment-remove"
                  aria-label={"移除 " + a.file.name}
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
