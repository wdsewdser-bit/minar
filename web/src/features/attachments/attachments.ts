import { t } from "../../i18n/translate.ts";
import { HotDrainingError, isDrainingStatus, retryWhileDraining } from "../../rpc/hotRetry.ts";
import type { UploadedAttachment } from "../../types.ts";

export interface AttachmentDraft {
  key: string;
  session: string;
  file: File;
  preview?: string;
  progress: number;
  status: "staged" | "uploading" | "ready" | "failed";
  uploaded?: UploadedAttachment;
  error?: string;
  waiting?: boolean;
}

export function fileError(file: Pick<File, "size" | "type" | "name">): string | undefined {
  if (file.size === 0) return t("An empty file cannot be uploaded");
  const image = file.type.startsWith("image/");
  if (image && !["image/png", "image/jpeg", "image/gif", "image/webp"].includes(file.type))
    return t("Pictures must be PNG, JPEG, GIF or WebP");
  if (file.size > (image ? 5 : 20) * 1024 * 1024)
    return image ? t("A picture can have at most 5 MiB") : t("A file can have at most 20 MiB");
  return undefined;
}

/** A message with pictures can still be sent then. */
export const PICTURES_LEFT_OUT = t(
  "Picture not delivered: without its gateway AGY leaves pictures out. Text and files can still be sent",
);

export function visionNotice(
  kind: string,
  _model: string,
  supports?: boolean,
  agyGateway?: boolean,
): string | undefined {
  if (kind === "agy" && !agyGateway) return PICTURES_LEFT_OUT;
  if (supports === false) return t("This model cannot see pictures. Choose one that can, then send again");
  return undefined;
}

export function attachmentUrl(a: UploadedAttachment): string {
  return "/api/sessions/" + encodeURIComponent(a.session_id) + "/attachments/" + encodeURIComponent(a.id);
}

/** Name a full disk explicitly; keep the status code otherwise. */
export function uploadError(status: number, body: string): string {
  let code = "";
  try {
    code = String(JSON.parse(body)?.error?.message ?? "");
  } catch {
    /* non-JSON body */
  }
  if (code === "STORAGE_FULL")
    return t(
      "The disk of the server is nearly full: at least 1 GB must stay free on the data drive. Free some space, then try again",
    );
  if (code === "ATTACHMENT_QUOTA_EXCEEDED")
    return t(
      "This session has reached its limit for attachments (200 files or 200 MiB). Start a new session to send more",
    );
  if (code === "IMAGE_TOO_LARGE") return t("The picture has more than 5 MiB. Make it smaller, then try again");
  if (code === "UNSUPPORTED_IMAGE_FORMAT")
    return t(
      "This picture cannot be used: its format is not supported, or its content does not match its type (PNG, JPEG, GIF and WebP work)",
    );
  return t("Not uploaded ({status}). Check the login, the type of the file and the limits, then try again", { status });
}

/** One attempt; a draining server rejects with HotDrainingError. */
function uploadOnce(
  session: string,
  file: File,
  csrf: string,
  onProgress: (n: number) => void,
  register: (abort: () => void) => void,
): Promise<UploadedAttachment> {
  const xhr = new XMLHttpRequest();
  register(() => xhr.abort());
  return new Promise<UploadedAttachment>((resolve, reject) => {
    xhr.open(
      "POST",
      "/api/sessions/" + encodeURIComponent(session) + "/attachments/upload/" + encodeURIComponent(file.name),
    );
    xhr.withCredentials = true;
    xhr.setRequestHeader("Content-Type", file.type || "application/octet-stream");
    xhr.setRequestHeader("X-Harness-CSRF", csrf);
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable) onProgress(Math.round((e.loaded / e.total) * 100));
    };
    xhr.onerror = () => reject(new Error(t("Network error. Click to try again")));
    xhr.onabort = () => reject(new Error(t("The upload was cancelled")));
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        try {
          resolve(JSON.parse(xhr.responseText));
        } catch {
          reject(new Error(t("The answer to the upload is not valid")));
        }
      } else if (isDrainingStatus(xhr.status, xhr.responseText)) reject(new HotDrainingError());
      else reject(new Error(uploadError(xhr.status, xhr.responseText)));
    };
    xhr.send(file);
  });
}

/**
 * Waits about 3 minutes for a server that drains for a deploy (503, HOT_DEPLOY_DRAINING) and tries again;
 * onWaiting(true) meanwhile.
 */
export function uploadFile(
  session: string,
  file: File,
  csrf: string,
  onProgress: (n: number) => void,
  onWaiting?: (waiting: boolean) => void,
): { promise: Promise<UploadedAttachment>; abort: () => void } {
  let cancelled = false;
  let current = () => {};
  const promise = retryWhileDraining(
    () => {
      onProgress(0);
      return uploadOnce(session, file, csrf, onProgress, (a) => {
        current = a;
      });
    },
    undefined,
    { onWaiting, cancelled: () => cancelled },
  );
  return {
    promise,
    abort: () => {
      cancelled = true;
      current();
    },
  };
}

/**
 * Paste: files become attachments; when plain text comes with them the default is kept so the browser inserts
 * the text (caret, selection and undo intact). Only a file-only paste is prevented.
 */
export function pasteHandling(fileCount: number, plainText: string): { attach: boolean; keepDefault: boolean } {
  return { attach: fileCount > 0, keepDefault: fileCount === 0 || plainText.length > 0 };
}
