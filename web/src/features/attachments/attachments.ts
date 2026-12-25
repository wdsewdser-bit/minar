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
  if (file.size === 0) return "不能上传空文件";
  const image = file.type.startsWith("image/");
  if (image && !["image/png", "image/jpeg", "image/gif", "image/webp"].includes(file.type))
    return "图片仅支持 PNG、JPEG、GIF、WebP";
  if (file.size > (image ? 5 : 20) * 1024 * 1024) return image ? "图片不能超过 5 MiB" : "文件不能超过 20 MiB";
  return undefined;
}

/** A message with pictures can still be sent then. */
export const PICTURES_LEFT_OUT = "图片未送达：AGY 未开网关时会跳过图片（文字和文件仍可发送）";

export function visionNotice(
  kind: string,
  _model: string,
  supports?: boolean,
  agyGateway?: boolean,
): string | undefined {
  if (kind === "agy" && !agyGateway) return PICTURES_LEFT_OUT;
  if (supports === false) return "当前模型不支持看图，请更换支持视觉的模型后再发送";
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
  if (code === "STORAGE_FULL") return "服务端磁盘空间不足（数据盘需保留至少 1 GB），请清理后重试";
  if (code === "ATTACHMENT_QUOTA_EXCEEDED") return "当前会话用户附件已达配额上限（200 个 / 200 MiB），请新开会话后再试";
  if (code === "IMAGE_TOO_LARGE") return "图片超过 5 MiB 限制，请压缩后重试";
  if (code === "UNSUPPORTED_IMAGE_FORMAT") return "图片格式不受支持或内容与类型不匹配（仅支持 PNG/JPEG/GIF/WebP）";
  return "上传失败（" + status + "），请检查登录、文件类型与配额后重试";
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
    xhr.onerror = () => reject(new Error("网络错误，点击重试"));
    xhr.onabort = () => reject(new Error("上传已取消"));
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        try {
          resolve(JSON.parse(xhr.responseText));
        } catch {
          reject(new Error("上传响应无效"));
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
