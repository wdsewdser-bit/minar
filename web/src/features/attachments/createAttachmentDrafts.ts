import { createSignal, onCleanup } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { randomUuid } from "../../lib/uuid.ts";
import type { UploadedAttachment } from "../../types.ts";
import { type AttachmentDraft, fileError, uploadFile } from "./attachments.ts";

export function createAttachmentDrafts(
  session: () => string | undefined,
  csrf: () => string,
  notice: (s: string) => void,
) {
  const [all, setAll] = createSignal<AttachmentDraft[]>([]);
  const aborters = new Map<string, () => void>();
  // Without a session, files are staged locally and uploaded once the first send creates one.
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
        notice(t("A message can have at most 20 attachments"));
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
  /** Hands the staged files to the new session; answers with the ids once all are uploaded. */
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
